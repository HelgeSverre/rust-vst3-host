//! VST3 plugin wrapper with safe API

use crate::{
    audio::{
        AudioBuffers, AudioBusConfig, AudioBusLayout, AudioLevels, BusAudioBuffers, EventBusLayout,
        PlanarAudioBuffers, PlanarInPlaceBuffers, PluginBusTopology,
    },
    error::{Error, Result},
    midi::{
        MidiChannel, MidiEvent, PluginEvent, PluginEventData, MAX_EVENT_PAYLOAD_BYTES,
        MAX_EVENT_TEXT_UNITS,
    },
    parameters::{
        Parameter, ParameterChange, ParameterFeedbackSource, ParameterMirrorEntry,
        ParameterMirrorStats, ParameterUpdate, MAX_PARAMETER_BATCH_SIZE,
    },
};
use crossbeam_queue::ArrayQueue;
use std::sync::{Arc, Mutex};

pub use crate::internal::plugin_impl::{BuiltCaches, CacheRebuild, ReplacedCaches};
pub use crate::transport::{TimeSignature, TransportCycle, TransportState, TransportValidity};

/// A `Send` + `Sync` handle for draining the MIDI a plugin emits (arpeggiators, MPE, MIDI
/// thru, …) without locking the audio thread.
///
/// Obtain one from [`Plugin::output_midi_handle`]. The plugin's audio thread pushes emitted
/// events into a lock-free bounded queue; this handle pops them from any other thread (e.g. a
/// UI poll loop) with no lock on either side — the lock-free counterpart to the audio-thread
/// drain in [`Plugin::take_output_midi`]. When the queue is full the oldest event is dropped,
/// so a host that stops polling can't grow it without bound.
///
/// Available for in-process plugins; the process-isolation path returns `None` (output MIDI
/// crosses the boundary in the IPC responses instead).
#[derive(Clone)]
pub struct OutputMidiConsumer {
    queue: Arc<ArrayQueue<PluginEvent>>,
}

impl OutputMidiConsumer {
    pub(crate) fn from_queue(queue: Arc<ArrayQueue<PluginEvent>>) -> Self {
        Self { queue }
    }

    /// Pop the oldest emitted event, or `None` if none are queued. Lock-free.
    pub fn pop(&self) -> Option<MidiEvent> {
        while let Some(event) = self.queue.pop() {
            if let Some(midi) = event.to_midi() {
                return Some(midi);
            }
        }
        None
    }

    /// Drain all currently queued events in emission order into a `Vec`. Lock-free pops; the
    /// returned `Vec` allocates on the calling thread (intended for a UI/control thread, not
    /// the audio thread — use [`pop`](Self::pop) in a loop to stay allocation-free).
    pub fn drain(&self) -> Vec<MidiEvent> {
        let mut out = Vec::new();
        while let Some(event) = self.pop() {
            out.push(event);
        }
        out
    }
}

/// A `Send` + `Sync` handle for draining every owned event a plugin emits.
#[derive(Clone)]
pub struct OutputEventConsumer {
    queue: Arc<ArrayQueue<PluginEvent>>,
}

impl OutputEventConsumer {
    pub(crate) fn from_queue(queue: Arc<ArrayQueue<PluginEvent>>) -> Self {
        Self { queue }
    }

    /// Pop the oldest emitted event, or `None` if none are queued.
    pub fn pop(&self) -> Option<PluginEvent> {
        self.queue.pop()
    }

    /// Drain all currently queued events in emission order.
    pub fn drain(&self) -> Vec<PluginEvent> {
        let mut out = Vec::new();
        while let Some(event) = self.pop() {
            out.push(event);
        }
        out
    }
}

/// Information about a VST3 plugin
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PluginInfo {
    /// Full path to the VST3 bundle/file
    pub path: std::path::PathBuf,
    /// Plugin name
    pub name: String,
    /// Vendor/manufacturer name
    pub vendor: String,
    /// Plugin version
    pub version: String,
    /// Plugin category (e.g., "Fx", "Instrument")
    pub category: String,
    /// Unique plugin ID
    pub uid: String,
    /// Number of audio input buses
    pub audio_inputs: u32,
    /// Number of audio output buses
    pub audio_outputs: u32,
    /// Whether the plugin accepts MIDI input
    pub has_midi_input: bool,
    /// Whether the plugin produces MIDI output
    pub has_midi_output: bool,
    /// Whether the plugin has a GUI
    pub has_gui: bool,
}

/// How a loaded [`Plugin`] instance is currently hosted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum HostingMode {
    /// Loaded directly in the host process.
    InProcess,
    /// Loaded inside an out-of-process `vst3-host-helper` worker over IPC.
    OutOfProcess,
}

/// Whether a loaded VST3 plugin combines its processor and edit controller into one COM object
/// or instantiates a separate `IEditController`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum ControllerArchitecture {
    /// One COM object implements both `IComponent` and `IEditController`.
    SingleComponent,
    /// `IComponent` and `IEditController` are distinct COM objects (potentially linked via
    /// `IConnectionPoint`).
    SplitComponent,
    /// The plugin exposes no `IEditController` (headless DSP processor only).
    ProcessorOnly,
}

/// Active sample precision negotiated with the plugin's `IAudioProcessor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum SamplePrecision {
    /// 32-bit floating-point samples (`kSample32`).
    F32,
    /// 64-bit floating-point samples (`kSample64`).
    F64,
}

/// Policy controlling whether the host speculatively calls `IEditController::createView`
/// during discovery, load, or capability/size queries before an editor is actually attached.
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum EditorProbePolicy {
    /// Probe `createView("editor")` during load (and on uncached `has_editor` /
    /// `get_editor_size` / `editor_can_resize` calls), releasing the unattached probe view.
    /// This is the backwards-compatible default.
    #[default]
    ProbeOnLoad,
    /// Never create speculative/throwaway `IPlugView` instances during load, discovery, or
    /// capability/size queries. `IEditController::createView` is invoked only when the host
    /// opens and attaches a real editor via [`Plugin::open_editor`] (or
    /// [`ControlLink::open_editor`]), and sizing comes strictly from the attached view.
    ///
    /// Because no probe runs at load, [`PluginInfo::has_gui`] stays `false` and
    /// [`Plugin::editor_capability`] reports [`EditorCapability::Unprobed`] (when an edit
    /// controller exists) instead of treating no-probe as proof of GUI support.
    Lazy,
}

/// Observed editor view availability for a loaded plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum EditorCapability {
    /// An editor view was confirmed (by a load-time probe or a successful [`Plugin::open_editor`]).
    Supported,
    /// An edit controller exists, but speculative `createView` probing was skipped under
    /// [`EditorProbePolicy::Lazy`]. Call [`Plugin::open_editor`] to attempt creating and
    /// attaching a real view.
    Unprobed,
    /// No edit controller exists, or creating an `"editor"` view returned null.
    Unsupported,
}

/// Owned live control/DSP capability and hosting-mode snapshot for a loaded [`Plugin`].
///
/// Exposes hosting mode, component/controller architecture, independent-controller support,
/// sample precision, in-place eligibility, editor capability, and optional VST3 interface
/// support without leaking raw COM handles.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PluginCapabilities {
    /// In-process vs out-of-process helper hosting.
    pub hosting_mode: HostingMode,
    /// Single-component vs split processor/controller vs processor-only.
    pub controller_architecture: ControllerArchitecture,
    /// Whether the plugin exposes an independent `IEditController` distinct from `IComponent`.
    pub supports_independent_controller: bool,
    /// Whether the processor and controller are linked over `IConnectionPoint`.
    pub has_connection_point: bool,
    /// Whether [`Plugin::control_link`] is available for split control-thread servicing.
    pub supports_control_link: bool,
    /// Active sample precision negotiated with `IAudioProcessor`.
    pub sample_precision: SamplePrecision,
    /// Whether the processor advertises 32-bit float processing (`kSample32`).
    pub supports_f32: bool,
    /// Whether the processor advertises 64-bit float processing (`kSample64`).
    pub supports_f64: bool,
    /// Whether the active audio bus layout and sample format currently qualify for zero-copy
    /// in-place processing through [`Plugin::process_planar_in_place`].
    pub supports_in_place_processing: bool,
    /// Editor probe policy active for this plugin instance.
    pub editor_probe_policy: EditorProbePolicy,
    /// Observed editor availability without triggering a speculative `createView`.
    pub editor_capability: EditorCapability,
    /// Whether the plugin exposes `IUnitInfo`.
    pub supports_units: bool,
    /// Whether the plugin exposes `INoteExpressionController`.
    pub supports_note_expression: bool,
    /// Whether the plugin exposes `IMidiMapping` or `IMidiMapping2`.
    pub supports_midi_mapping: bool,
    /// Whether the plugin exposes `IKeyswitchController`.
    pub supports_keyswitches: bool,
    /// Current `IPrefetchableSupport` value, if declared by the processor.
    pub prefetchable_support: Option<u32>,
    /// Current processing latency in samples.
    pub latency_samples: u32,
    /// Current tail length in samples.
    pub tail_samples: u32,
}

/// Refreshable owned metadata snapshot of a loaded [`Plugin`]: live [`PluginInfo`], live
/// audio/event bus topology, and control/DSP capability metadata.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PluginMetadata {
    /// Live [`PluginInfo`] snapshot reflecting current bus counts, MIDI flags, and GUI state.
    pub info: PluginInfo,
    /// Live audio and event bus topology.
    pub topology: PluginBusTopology,
    /// Live control/DSP capability and hosting-mode snapshot.
    pub capabilities: PluginCapabilities,
}

/// Validate a borrowed out-of-place [`PlanarAudioBuffers`] against the current audio bus layout.
pub(crate) fn validate_planar_buffers_against_layout(
    layout: &AudioBusLayout,
    buffers: &PlanarAudioBuffers<'_, '_, '_>,
) -> Result<()> {
    if buffers.inputs.len() != layout.inputs.len() {
        return Err(Error::InvalidParameter(format!(
            "input bus count mismatch: expected {}, got {}",
            layout.inputs.len(),
            buffers.inputs.len()
        )));
    }
    if buffers.outputs.len() != layout.outputs.len() {
        return Err(Error::InvalidParameter(format!(
            "output bus count mismatch: expected {}, got {}",
            layout.outputs.len(),
            buffers.outputs.len()
        )));
    }
    for (index, (supplied, expected)) in buffers.inputs.iter().zip(&layout.inputs).enumerate() {
        if supplied.active != expected.active {
            return Err(Error::InvalidParameter(format!(
                "input bus {index} activation is stale: expected {}, got {}",
                expected.active, supplied.active
            )));
        }
        if expected.active {
            if supplied.channels.len() != expected.channel_count {
                return Err(Error::InvalidParameter(format!(
                    "input bus {index} channel count mismatch: expected {}, got {}",
                    expected.channel_count,
                    supplied.channels.len()
                )));
            }
            for (ch_index, channel) in supplied.channels.iter().enumerate() {
                if channel.len() < buffers.num_samples {
                    return Err(Error::InvalidParameter(format!(
                        "input bus {index} channel {ch_index} is too short: need {} frames, got {}",
                        buffers.num_samples,
                        channel.len()
                    )));
                }
            }
        } else if !supplied.channels.is_empty() && supplied.channels.len() != expected.channel_count
        {
            return Err(Error::InvalidParameter(format!(
                "inactive input bus {index} channel count mismatch: expected 0 or {}, got {}",
                expected.channel_count,
                supplied.channels.len()
            )));
        }
    }
    for (index, (supplied, expected)) in buffers.outputs.iter().zip(&layout.outputs).enumerate() {
        if supplied.active != expected.active {
            return Err(Error::InvalidParameter(format!(
                "output bus {index} activation is stale: expected {}, got {}",
                expected.active, supplied.active
            )));
        }
        if expected.active {
            if supplied.channels.len() != expected.channel_count {
                return Err(Error::InvalidParameter(format!(
                    "output bus {index} channel count mismatch: expected {}, got {}",
                    expected.channel_count,
                    supplied.channels.len()
                )));
            }
            for (ch_index, channel) in supplied.channels.iter().enumerate() {
                if channel.len() < buffers.num_samples {
                    return Err(Error::InvalidParameter(format!(
                        "output bus {index} channel {ch_index} is too short: need {} frames, got {}",
                        buffers.num_samples,
                        channel.len()
                    )));
                }
            }
        } else if !supplied.channels.is_empty() && supplied.channels.len() != expected.channel_count
        {
            return Err(Error::InvalidParameter(format!(
                "inactive output bus {index} channel count mismatch: expected 0 or {}, got {}",
                expected.channel_count,
                supplied.channels.len()
            )));
        }
    }
    Ok(())
}

/// Whether `layout` satisfies the bus-shape requirements for in-place processing (each output
/// bus `i` matches input bus `i` in activation state and channel count; any remaining input
/// buses are passed as read-only `aux_inputs`).
pub(crate) fn audio_layout_supports_in_place(layout: &AudioBusLayout) -> bool {
    layout.outputs.len() <= layout.inputs.len()
        && layout
            .outputs
            .iter()
            .zip(&layout.inputs)
            .all(|(output, input)| {
                output.active == input.active && output.channel_count == input.channel_count
            })
}

/// Validate borrowed [`PlanarInPlaceBuffers`] against the current audio bus layout.
pub(crate) fn validate_planar_in_place_against_layout(
    layout: &AudioBusLayout,
    buffers: &PlanarInPlaceBuffers<'_, '_, '_>,
) -> Result<()> {
    if !audio_layout_supports_in_place(layout) {
        return Err(Error::InvalidParameter(format!(
            "audio bus layout does not support in-place processing (inputs: {}, outputs: {}); \
             use process_planar for asymmetric or mismatched bus shapes",
            layout.inputs.len(),
            layout.outputs.len()
        )));
    }
    if buffers.buses.len() != layout.outputs.len() {
        return Err(Error::InvalidParameter(format!(
            "in-place bus count mismatch: expected {}, got {}",
            layout.outputs.len(),
            buffers.buses.len()
        )));
    }
    let expected_aux = layout.inputs.len() - layout.outputs.len();
    if buffers.aux_inputs.len() != expected_aux {
        return Err(Error::InvalidParameter(format!(
            "auxiliary input bus count mismatch: expected {expected_aux}, got {}",
            buffers.aux_inputs.len()
        )));
    }
    for (index, (supplied, expected)) in buffers.buses.iter().zip(&layout.outputs).enumerate() {
        if supplied.active != expected.active {
            return Err(Error::InvalidParameter(format!(
                "in-place bus {index} activation is stale: expected {}, got {}",
                expected.active, supplied.active
            )));
        }
        if expected.active {
            if supplied.channels.len() != expected.channel_count {
                return Err(Error::InvalidParameter(format!(
                    "in-place bus {index} channel count mismatch: expected {}, got {}",
                    expected.channel_count,
                    supplied.channels.len()
                )));
            }
            for (ch_index, channel) in supplied.channels.iter().enumerate() {
                if channel.len() < buffers.num_samples {
                    return Err(Error::InvalidParameter(format!(
                        "in-place bus {index} channel {ch_index} is too short: need {} frames, got {}",
                        buffers.num_samples,
                        channel.len()
                    )));
                }
            }
        } else if !supplied.channels.is_empty() && supplied.channels.len() != expected.channel_count
        {
            return Err(Error::InvalidParameter(format!(
                "inactive in-place bus {index} channel count mismatch: expected 0 or {}, got {}",
                expected.channel_count,
                supplied.channels.len()
            )));
        }
    }
    let aux_start = layout.outputs.len();
    for (offset, (supplied, expected)) in buffers
        .aux_inputs
        .iter()
        .zip(&layout.inputs[aux_start..])
        .enumerate()
    {
        let bus_index = aux_start + offset;
        if supplied.active != expected.active {
            return Err(Error::InvalidParameter(format!(
                "auxiliary input bus {bus_index} activation is stale: expected {}, got {}",
                expected.active, supplied.active
            )));
        }
        if expected.active {
            if supplied.channels.len() != expected.channel_count {
                return Err(Error::InvalidParameter(format!(
                    "auxiliary input bus {bus_index} channel count mismatch: expected {}, got {}",
                    expected.channel_count,
                    supplied.channels.len()
                )));
            }
            for (ch_index, channel) in supplied.channels.iter().enumerate() {
                if channel.len() < buffers.num_samples {
                    return Err(Error::InvalidParameter(format!(
                        "auxiliary input bus {bus_index} channel {ch_index} is too short: need {} frames, got {}",
                        buffers.num_samples,
                        channel.len()
                    )));
                }
            }
        } else if !supplied.channels.is_empty() && supplied.channels.len() != expected.channel_count
        {
            return Err(Error::InvalidParameter(format!(
                "inactive auxiliary input bus {bus_index} channel count mismatch: expected 0 or {}, got {}",
                expected.channel_count,
                supplied.channels.len()
            )));
        }
    }
    Ok(())
}

/// A saved plugin preset: the plugin's identity plus its opaque state blob.
///
/// Written/read by [`Plugin::save_preset`] / [`Plugin::load_preset`]. The `uid` lets a
/// loader reject a preset that belongs to a different plugin (whose state bytes would be
/// meaningless or harmful).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PluginPreset {
    /// The originating plugin's unique class id ([`PluginInfo::uid`]).
    pub uid: String,
    /// The originating plugin's display name (for friendly mismatch messages).
    pub plugin_name: String,
    /// The plugin's opaque serialized state (from [`Plugin::save_state`]).
    pub state: Vec<u8>,
}

/// Why a plugin is being handed a state blob.
///
/// VST3 lets a plugin ask *where* the state it is being given came from: the host attaches an
/// `IStreamAttributes` list to the `IBStream` it passes to `setState`, and the plugin reads the
/// `PresetAttributes::kStateType` key from it. The SDK ships `Vst::Helpers::isProjectState()`
/// for exactly this — it answers "yes" only for `StateType::kProject` and "this came from a
/// preset" for every other value — and plugins use the answer to decide what to restore (a
/// preset should not, for instance, drag a project's per-instance routing along with it).
///
/// Pass this to [`Plugin::load_state_with_context`]. [`Plugin::load_state`] uses
/// [`StateContext::Project`]; [`Plugin::load_vstpreset`] and [`Plugin::load_preset`] use
/// [`StateContext::Preset`] with the file they read.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum StateContext {
    /// The blob is part of a host session/project restore.
    ///
    /// Tags the stream `StateType::kProject` — "the state is restored from a project loading
    /// or it is saved in a project".
    #[default]
    Project,
    /// The blob came from a standalone preset file.
    ///
    /// Tags the stream `StateType::kTrackPreset`. Of the three values the SDK defines,
    /// `kProject` is explicitly the project case and `kDefault` is narrower than it looks —
    /// "the state is restored from a preset (marked as *default*) or the host wants to store a
    /// default state of the plug-in" — so claiming it for a preset the user picked would tell
    /// the plugin this is its initialization patch. `kTrackPreset` ("the state is restored from
    /// a track preset") is the SDK's remaining preset-file value, and it is what makes
    /// `Vst::Helpers::isProjectState()` answer "came from a preset" rather than the
    /// "host doesn't implement this" it returns when the attribute is missing entirely.
    Preset {
        /// Full path of the file the state was read from, when the caller knows it.
        ///
        /// Published as `PresetAttributes::kFilePathStringType` ("full file path string (if
        /// available) where the preset comes from"); left off the stream when `None`.
        ///
        /// Text rather than a `PathBuf` because it is published as a UTF-16 stream attribute
        /// and crosses the process-isolation boundary as JSON, neither of which can carry a
        /// non-UTF-8 path. [`StateContext::preset_from_path`] does the lossy conversion once,
        /// where it is visible.
        path: Option<String>,
    },
}

impl StateContext {
    /// A preset load whose source file is unknown (state handed over in memory, say).
    pub fn preset() -> Self {
        Self::Preset { path: None }
    }

    /// A preset load from `path`, which the plugin will see as the stream's file path.
    pub fn preset_from_path(path: impl AsRef<std::path::Path>) -> Self {
        Self::Preset {
            path: Some(path.as_ref().to_string_lossy().into_owned()),
        }
    }

    /// The source file this state came from, when one is known.
    pub fn file_path(&self) -> Option<&std::path::Path> {
        match self {
            Self::Project => None,
            Self::Preset { path } => path.as_deref().map(std::path::Path::new),
        }
    }
}

/// The two independent state streams defined by VST3.
///
/// This stays private to the crate. Public callers continue to exchange an opaque `Vec<u8>`;
/// the versioned envelope below lets that API preserve both streams while still accepting the
/// raw component blobs returned by older releases.
pub(crate) struct StateSnapshot {
    pub component: Vec<u8>,
    pub controller: Option<Vec<u8>>,
}

const STATE_SNAPSHOT_MAGIC: &[u8; 16] = b"VST3HOST_STATE\0\0";
const STATE_SNAPSHOT_VERSION: u32 = 1;
const STATE_SNAPSHOT_HEADER_SIZE: usize = 16 + 4 + 4 + 4;
const NO_CONTROLLER_STATE: u32 = u32::MAX;
/// Preserve the pre-envelope state capacity: component and controller payloads may together use
/// the same 64 MiB that a host-provided `MemoryStream` permits.
const MAX_STATE_SNAPSHOT_PAYLOAD_BYTES: usize =
    crate::internal::com_implementations::MAX_STREAM_BYTES;
pub(crate) const MAX_STATE_SNAPSHOT_BYTES: usize =
    STATE_SNAPSHOT_HEADER_SIZE + MAX_STATE_SNAPSHOT_PAYLOAD_BYTES;

pub(crate) fn encode_state_snapshot(snapshot: &StateSnapshot) -> Result<Vec<u8>> {
    let component_len = u32::try_from(snapshot.component.len())
        .map_err(|_| Error::Other("component state is too large".to_string()))?;
    let controller_len = match snapshot.controller.as_ref() {
        Some(state) => u32::try_from(state.len())
            .map_err(|_| Error::Other("controller state is too large".to_string()))?,
        None => NO_CONTROLLER_STATE,
    };
    let payload_size = snapshot
        .component
        .len()
        .checked_add(snapshot.controller.as_ref().map_or(0, Vec::len))
        .ok_or_else(|| Error::Other("plugin state size overflow".to_string()))?;
    let total = STATE_SNAPSHOT_HEADER_SIZE
        .checked_add(payload_size)
        .ok_or_else(|| Error::Other("plugin state size overflow".to_string()))?;
    if payload_size > MAX_STATE_SNAPSHOT_PAYLOAD_BYTES {
        return Err(Error::Other(format!(
            "combined plugin state payload is too large ({payload_size} bytes, maximum \
             {MAX_STATE_SNAPSHOT_PAYLOAD_BYTES})"
        )));
    }

    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(STATE_SNAPSHOT_MAGIC);
    out.extend_from_slice(&STATE_SNAPSHOT_VERSION.to_le_bytes());
    out.extend_from_slice(&component_len.to_le_bytes());
    out.extend_from_slice(&controller_len.to_le_bytes());
    out.extend_from_slice(&snapshot.component);
    if let Some(controller) = snapshot.controller.as_ref() {
        out.extend_from_slice(controller);
    }
    Ok(out)
}

pub(crate) fn decode_state_snapshot(data: &[u8]) -> Result<StateSnapshot> {
    if !data.starts_with(STATE_SNAPSHOT_MAGIC) {
        if data.len() > MAX_STATE_SNAPSHOT_PAYLOAD_BYTES {
            return Err(Error::Other(format!(
                "legacy component state is too large ({} bytes, maximum \
                 {MAX_STATE_SNAPSHOT_PAYLOAD_BYTES})",
                data.len()
            )));
        }
        return Ok(StateSnapshot {
            component: data.to_vec(),
            controller: None,
        });
    }
    if data.len() < STATE_SNAPSHOT_HEADER_SIZE {
        return Err(Error::Other(
            "truncated vst3-host state snapshot header".to_string(),
        ));
    }
    let version = read_snapshot_u32(&data[16..20]);
    if version != STATE_SNAPSHOT_VERSION {
        return Err(Error::Other(format!(
            "unsupported vst3-host state snapshot version {version}"
        )));
    }
    let component_len = read_snapshot_u32(&data[20..24]) as usize;
    let encoded_controller_len = read_snapshot_u32(&data[24..28]);
    let controller_len =
        (encoded_controller_len != NO_CONTROLLER_STATE).then_some(encoded_controller_len as usize);
    let payload_size = component_len
        .checked_add(controller_len.unwrap_or(0))
        .ok_or_else(|| Error::Other("plugin state size overflow".to_string()))?;
    let expected = STATE_SNAPSHOT_HEADER_SIZE
        .checked_add(payload_size)
        .ok_or_else(|| Error::Other("plugin state size overflow".to_string()))?;
    if expected != data.len() || expected > MAX_STATE_SNAPSHOT_BYTES {
        return Err(Error::Other(format!(
            "invalid vst3-host state snapshot size (header describes {expected} bytes, got {})",
            data.len()
        )));
    }
    let component_start = STATE_SNAPSHOT_HEADER_SIZE;
    let component_end = component_start + component_len;
    Ok(StateSnapshot {
        component: data[component_start..component_end].to_vec(),
        controller: controller_len.map(|len| data[component_end..component_end + len].to_vec()),
    })
}

fn read_snapshot_u32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

/// A plugin unit (from `IUnitInfo`) and its program list, if any.
///
/// Units form a hierarchy (via [`parent_id`](Self::parent_id)); a unit may carry a named
/// program list (e.g. a synth's factory patches). Query with [`Plugin::get_units`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PluginUnit {
    /// Unit id (unique within the plugin; the root unit is conventionally `0`).
    pub id: i32,
    /// Parent unit id, or `-1` for the root.
    pub parent_id: i32,
    /// Unit display name.
    pub name: String,
    /// Program-list id associated with this unit, or `None` when it has no program list.
    pub program_list_id: Option<i32>,
    /// Program names in this unit's program list (empty if the unit has none).
    pub programs: Vec<String>,
    /// Per program, in [`programs`](Self::programs)' order, the attributes of
    /// [`PROGRAM_ATTRIBUTES`] that `IUnitInfo::getProgramInfo` answers, as `(attribute,
    /// value)`; an attribute the plugin refuses or leaves empty is left out. Empty for a
    /// unit with no program list.
    #[serde(default)]
    pub program_attributes: Vec<Vec<(String, String)>>,
}

/// The root unit: id `0`, parent `-1`, no name and no program list. For a struct literal that
/// names only the fields it sets: `PluginUnit { id: 1, parent_id: 0, ..Default::default() }`.
impl Default for PluginUnit {
    fn default() -> Self {
        Self {
            id: 0,
            parent_id: -1,
            name: String::new(),
            program_list_id: None,
            programs: Vec::new(),
            program_attributes: Vec::new(),
        }
    }
}

/// The `PresetAttributes` a unit's programs are asked for: the musical instrument, style
/// and character a plugin files each program under, often `|`-joined (`Synth|Pad`).
pub const PROGRAM_ATTRIBUTES: [&str; 3] = ["MusicalInstrument", "MusicalStyle", "MusicalCharacter"];

/// A plugin-provided name for a MIDI pitch in a particular program.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProgramPitchName {
    /// MIDI pitch number (`0..=127`).
    pub midi_pitch: i16,
    /// Plugin-provided display name.
    pub name: String,
}

/// Host automation mode reported to controllers implementing `IAutomationState`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum AutomationState {
    /// Automation is disabled.
    Off,
    /// Read existing automation.
    Read,
    /// Write automation.
    Write,
    /// Read and write automation.
    ReadWrite,
}

/// What kind of parameter-edit gesture event a plugin's editor reported.
///
/// VST3 editors bracket a user gesture with `beginEdit`/`endEdit` (e.g. mouse-down /
/// mouse-up on a knob) and report the values in between with `performEdit`. Capturing the
/// brackets — not just the value changes — lets a host distinguish a deliberate, completed
/// edit from intermediate drag values, coalesce automation into one undo step, or know when a
/// gesture is in progress.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum ParameterEditKind {
    /// The user started editing this parameter (`IComponentHandler::beginEdit`).
    BeginGesture,
    /// The parameter's value changed (`IComponentHandler::performEdit`); carries the new
    /// normalized value in [`ParameterEdit::value`].
    ValueChange,
    /// The user finished editing this parameter (`IComponentHandler::endEdit`).
    EndGesture,
}

/// Explicit processor/component and edit-controller state streams captured from a plugin.
///
/// VST3 defines two independent state streams: the processor/component stream
/// (`IComponent::getState`) and, for split-component plugins, the edit-controller stream
/// (`IEditController::getState`). Combined single-component plugins expose both interfaces on
/// one object, so [`controller`](Self::controller) is always `None` when
/// [`single_component`](Self::single_component) is `true`.
///
/// Returned by [`ControlLink::capture_state`]. Convert back into an opaque [`Plugin::load_state`]
/// blob with [`Self::to_state_bytes`], or into a standard `.vstpreset` container with
/// [`Self::to_vstpreset_bytes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginStateSnapshot {
    /// Canonical plugin class UID ([`PluginInfo::uid`]).
    pub class_uid: String,
    /// Whether `IComponent` and `IEditController` are the same combined COM object.
    pub single_component: bool,
    /// Raw `IComponent::getState` stream bytes.
    pub component: Vec<u8>,
    /// Raw `IEditController::getState` stream bytes for split-component plugins, or `None` for
    /// single-component plugins or controllers that omit separate state.
    pub controller: Option<Vec<u8>>,
}

impl PluginStateSnapshot {
    /// Encode both streams into the versioned opaque blob accepted by [`Plugin::load_state`] and
    /// [`Plugin::load_state_with_context`].
    pub fn to_state_bytes(&self) -> Result<Vec<u8>> {
        encode_state_snapshot(&StateSnapshot {
            component: self.component.clone(),
            controller: self.controller.clone(),
        })
    }

    /// Encode both streams into a standard Steinberg `.vstpreset` container tagged with
    /// [`class_uid`](Self::class_uid).
    pub fn to_vstpreset_bytes(&self) -> Result<Vec<u8>> {
        vstpreset::build(&self.class_uid, &self.component, self.controller.as_deref())
    }
}

/// What a control thread does for a loaded plugin without holding the [`Plugin`], from
/// [`Plugin::control_link`].
///
/// A host whose audio thread holds the `Plugin` would otherwise take it from that thread for
/// two chores, and a block that arrives meanwhile cannot render. [`service`](Self::service)
/// applies to the edit controller the values `process` was handed off the control thread,
/// which the `Plugin`'s own control-thread calls otherwise apply; call it on the thread that
/// loaded the plugin, each UI frame, so the plugin's editor follows automation.
/// [`take_dirty`](Self::take_dirty) reports `setDirty(true)`, and
/// [`take_host_notifications`](Self::take_host_notifications) drains the plugin's requests so
/// their queue never fills and refuses them. The link may outlive the plugin: after the plugin
/// is dropped `service` does nothing.
#[derive(Clone)]
pub struct ControlLink {
    shared: std::sync::Arc<crate::internal::plugin_impl::ControlShared>,
}

impl ControlLink {
    pub(crate) fn new(shared: std::sync::Arc<crate::internal::plugin_impl::ControlShared>) -> Self {
        Self { shared }
    }

    /// Apply the values waiting for the edit controller (both audio-thread parameter updates and
    /// staged processor `outputParameterChanges` feedback) and return how many were delivered,
    /// and service a bounded batch of pending foreground VST3 Data Exchange blocks without
    /// copying diagnostic snapshots. On the thread that loaded the plugin only; anywhere else,
    /// and once the plugin is dropped, nothing. It never takes the `Plugin`, and the audio
    /// thread never takes the lock it takes.
    pub fn service(&self) -> usize {
        self.shared.service()
    }

    /// Whether the plugin's `IComponent` and `IEditController` are the same combined COM object.
    ///
    /// Combined single-component plugins do not have a separate controller state stream, and
    /// [`Self::capture_state`] / [`Self::save_state`] / [`Self::save_vstpreset`] refuse to call
    /// `IComponent::getState` concurrently while audio processing is active.
    pub fn is_single_component(&self) -> bool {
        self.shared.is_single_component()
    }

    /// Whether the plugin is currently in the processing state.
    pub fn is_processing(&self) -> bool {
        self.shared.is_processing()
    }

    /// Read a parameter's current normalized value (`0.0..=1.0`) directly from `IEditController`
    /// without locking the `Plugin`. Control thread only.
    pub fn get_parameter(&self, id: u32) -> Result<f64> {
        self.shared.get_parameter(id)
    }

    /// Enumerate all parameters directly from `IEditController` without locking the `Plugin`.
    /// Control thread only.
    pub fn get_parameters(&self) -> Result<Vec<Parameter>> {
        self.shared.get_parameters()
    }

    /// Format a normalized parameter value (`0.0..=1.0`) as the plugin's own display string via
    /// `IEditController::getParamStringByValue`, without locking the `Plugin`. Control thread
    /// only.
    pub fn format_parameter(&self, id: u32, normalized: f64) -> Result<String> {
        self.shared.format_parameter(id, normalized)
    }

    /// Parse a human-readable display string into a normalized parameter value (`0.0..=1.0`) via
    /// `IEditController::getParamValueByString`, without locking the `Plugin`. Control thread
    /// only. Rejects empty/invalid parse responses or values outside `0.0..=1.0`.
    pub fn parse_parameter(&self, id: u32, text: &str) -> Result<f64> {
        self.shared.parse_parameter(id, text)
    }

    /// Capture explicit component and controller state streams without locking the `Plugin`.
    ///
    /// Control thread only. For split-component plugins (`!is_single_component()`), both
    /// `IComponent::getState` and `IEditController::getState` are captured safely alongside
    /// processing. For combined single-component plugins (`is_single_component()`), this refuses
    /// to call `IComponent::getState` while processing is active so audio processing is never
    /// entered unsafely; stop processing first or save through [`Plugin::save_state`].
    pub fn capture_state(&self) -> Result<PluginStateSnapshot> {
        self.shared.capture_state()
    }

    /// Capture the plugin's state as an opaque blob compatible with [`Plugin::load_state`],
    /// without locking the `Plugin`. Enforces the same control-thread and combined-component
    /// safety rules as [`Self::capture_state`].
    pub fn save_state(&self) -> Result<Vec<u8>> {
        self.capture_state()?.to_state_bytes()
    }

    /// Capture only the edit controller's state (`IEditController::getState`) without touching
    /// `IComponent` or locking the `Plugin`. Control thread only.
    ///
    /// Returns `Ok(None)` for combined single-component plugins (which have no separate
    /// controller stream) and for split controllers that decline `getState`. Safe even while
    /// audio processing is active.
    pub fn capture_controller_state(&self) -> Result<Option<Vec<u8>>> {
        self.shared.capture_controller_state()
    }

    /// Drain coalesced processor-originated `outputParameterChanges` feedback as
    /// `(parameter_id, normalized_value)` pairs for host observers (meters, analyzers, UI
    /// readouts), without locking the `Plugin`.
    ///
    /// Independent of controller delivery ([`Self::service`]) and independent of explicit editor
    /// gestures ([`Plugin::take_parameter_edits`]): draining here never steals updates from the
    /// plugin's own edit controller, and output values never become automation writes.
    pub fn drain_output_parameter_changes(&self) -> Vec<(u32, f64)> {
        self.shared.drain_output_parameter_changes()
    }

    /// Drain coalesced latest values for one [`ParameterFeedbackSource`] from the bounded
    /// parameter mirror, without locking the `Plugin`.
    pub fn drain_parameter_mirror(
        &self,
        source: ParameterFeedbackSource,
    ) -> Vec<ParameterMirrorEntry> {
        self.shared.drain_parameter_mirror(source)
    }

    /// Read the latest current-revision mirrored value for parameter `id` across all sources,
    /// preferring the newest write generation so a stale preset refresh cannot supersede a newer
    /// edit. Lock-free and allocation-free.
    pub fn latest_parameter_value(&self, id: u32) -> Option<ParameterMirrorEntry> {
        self.shared.latest_parameter_value(id)
    }

    /// Read the latest current-revision mirrored value for parameter `id` from one specific
    /// [`ParameterFeedbackSource`]. Lock-free and allocation-free.
    pub fn latest_parameter_value_for(
        &self,
        source: ParameterFeedbackSource,
        id: u32,
    ) -> Option<ParameterMirrorEntry> {
        self.shared.latest_parameter_value_for(source, id)
    }

    /// Return revision, generation, and overflow statistics for the bounded parameter mirror.
    pub fn parameter_mirror_stats(&self) -> ParameterMirrorStats {
        self.shared.parameter_mirror_stats()
    }

    /// Snapshot all current controller parameter values into the [`ParameterFeedbackSource::PresetRefresh`]
    /// lane on the control thread, skipping any parameter superseded by a newer edit generation
    /// or restore revision. Returns how many entries were recorded.
    pub fn refresh_parameter_mirror(&self) -> Result<usize> {
        self.shared.refresh_parameter_mirror()
    }

    /// Whether the plugin called `IComponentHandler2::setDirty(true)` since the last call, and
    /// clears it, on any thread. It is raised even when the notification queue
    /// [`Plugin::take_host_notifications`] drains is full and refuses the call.
    pub fn take_dirty(&self) -> bool {
        self.shared.take_dirty()
    }

    /// Drain the requests [`Plugin::take_host_notifications`] drains, from the same queues, on
    /// any thread, without the `Plugin`; each request is drained by one or the other. A request
    /// that invalidates the unit cache is acted on at the `Plugin`'s next control-thread call,
    /// a [`Plugin::take_host_notifications`] among them, since only the `Plugin` holds the
    /// cache. Never takes a lock the audio thread takes. Allocates the returned `Vec`.
    pub fn take_host_notifications(&self) -> Vec<HostNotification> {
        self.shared.take_host_notifications()
    }

    /// Take the `restartComponent` flags [`Plugin::take_restart_flags`] takes, from the same
    /// word, on any thread, without the `Plugin`; each flag is taken by one or the other. Marks
    /// the MIDI-mapping and program-change tables a flag leaves stale, for
    /// [`Self::take_cache_rebuild`], and the unit list a flag leaves stale, which the `Plugin`
    /// forgets at its next control-thread call. Atomic swaps and ors: it neither waits on nor
    /// takes a lock, and allocates nothing.
    ///
    /// A latency or IO restart taken here is applied by the `Plugin`'s next
    /// [`Plugin::service_host_requests`], which stops, reconfigures and restarts processing for
    /// it but does not report it again. So a host that takes the flags here must still call
    /// `service_host_requests` on the thread that loaded the plugin, which also delivers the
    /// messages the plugin's halves sent each other.
    pub fn take_restart_flags(&self) -> RestartFlags {
        self.shared.take_link_restart_flags()
    }

    /// Take the MIDI-mapping and program-change tables marked stale since the last rebuild was
    /// taken, here or by [`Plugin::take_cache_rebuild`], without the `Plugin`: `None` when none
    /// is, off the thread that loaded the plugin, or once the plugin is dropped. A restart, a
    /// host-request drain, and after [`Plugin::defer_cache_rebuilds`] a restore of state, program
    /// data or unit data, mark them. Build it with [`CacheRebuild::build`] and install it with
    /// [`Plugin::install_caches`]. Reads the event input bus count under a lock the audio thread
    /// never takes.
    pub fn take_cache_rebuild(&self) -> Option<CacheRebuild> {
        self.shared.take_cache_rebuild()
    }

    /// Whether the plugin has a confirmed editor, without the `Plugin`: its confirmed
    /// load-time/open state, an open editor, or — under [`EditorProbePolicy::ProbeOnLoad`] — a
    /// probe view built and released. Under [`EditorProbePolicy::Lazy`], never calls
    /// `createView` and returns `false` while [`Self::editor_capability`] is
    /// [`EditorCapability::Unprobed`]. On the thread that loaded the plugin.
    pub fn has_editor(&self) -> bool {
        self.shared.has_editor()
    }

    /// Observed editor availability without creating a speculative view.
    pub fn editor_capability(&self) -> EditorCapability {
        self.shared.editor_capability()
    }

    /// Build the editor's view and attach it to `parent`, as [`Plugin::open_editor`] does, but
    /// without the `Plugin`: VST 3 runs the view on the UI thread beside `process`, so the
    /// audio thread's lock is not held across `createView` or `attached`. On the thread that
    /// loaded the plugin. Refuses an editor already open, by this link or the `Plugin`.
    pub fn open_editor(&self, parent: WindowHandle) -> Result<()> {
        self.shared.open_editor(parent.0)
    }

    /// [`Self::open_editor`], calling `fit` with the size the view reports just before it is
    /// attached, when it reports a usable one, so the window can size `parent` to it first.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) fn open_editor_fitting(
        &self,
        parent: WindowHandle,
        fit: impl FnOnce((i32, i32)),
    ) -> Result<()> {
        self.shared.open_editor_fitting(parent.0, fit)
    }

    /// Detach and release the editor's view, as [`Plugin::close_editor`] does, without the
    /// `Plugin`. Nothing when no editor is open.
    pub fn close_editor(&self) -> Result<()> {
        self.shared.close_editor()
    }

    /// Drive the Linux `IRunLoop` timers and file-descriptor events the editor registered, as
    /// [`Plugin::service_run_loop`] does, without the `Plugin`. VSTGUI editors on Linux paint
    /// and respond only while this runs: call it on the UI thread every frame while an editor
    /// is open. Nothing when nothing is registered, and on other platforms, whose editors run on
    /// the platform's own event loop.
    pub fn service_run_loop(&self) {
        self.shared.service_run_loop();
    }

    /// The open editor's size in pixels, or `None` when no editor is open.
    pub fn editor_size(&self) -> Option<Result<(i32, i32)>> {
        self.shared.open_editor_size()
    }

    /// Take the size the editor last asked its window for, as
    /// [`Plugin::take_editor_resize_request`] does, without the `Plugin`.
    pub fn take_editor_resize_request(&self) -> Option<(i32, i32)> {
        self.shared.editor.take_resize_request()
    }

    /// Write the plugin's state to `path` as a `.vstpreset`, as [`Plugin::save_vstpreset`]
    /// does, without the `Plugin`. Enforces the same control-thread and combined-component
    /// safety rules as [`Self::capture_state`]. A load still goes through the `Plugin`, since
    /// `setState` stops processing first.
    pub fn save_vstpreset<P: AsRef<std::path::Path>>(&self, path: P) -> Result<()> {
        let bytes = self.capture_state()?.to_vstpreset_bytes()?;
        std::fs::write(path, bytes).map_err(|e| Error::Other(format!("write vstpreset: {e}")))?;
        Ok(())
    }

    /// Offer the open editor a content scale, kept for the next open, as
    /// [`Plugin::set_editor_scale_factor`] does, without the `Plugin`.
    pub fn set_editor_scale_factor(&self, factor: f32) -> Result<bool> {
        self.shared.set_editor_scale_factor(factor)
    }
}

/// A single parameter-edit gesture event reported by a plugin's own editor.
///
/// Drained in order via [`Plugin::take_parameter_edits`]. This is the richer superset of
/// [`Plugin::get_parameter_changes`]: where that drains only the value changes, this preserves
/// the begin/change/end ordering so a host can reconstruct each gesture.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ParameterEdit {
    /// Parameter id the gesture targets.
    pub id: u32,
    /// Which gesture phase this event is.
    pub kind: ParameterEditKind,
    /// The new normalized value (`0.0..=1.0`), present only for
    /// [`ParameterEditKind::ValueChange`]; `None` for begin/end brackets.
    pub value: Option<f64>,
}

/// A control-plane action requested by a plugin through `IComponentHandler2`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ProgressKind {
    /// Deferred restoration of plugin state.
    AsyncStateRestoration,
    /// Work performed for the plugin's user interface.
    UiBackgroundTask,
    /// A newer SDK progress kind unknown to this host version.
    Other(u32),
}

/// An equality-safe normalized progress value.
///
/// Construction rejects NaN, infinities, and values outside `0.0..=1.0`, allowing progress
/// notifications to retain exact equality and lossless process-isolation serialization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProgressValue(u64);

impl ProgressValue {
    /// Construct a valid normalized progress value.
    pub fn new(value: f64) -> Option<Self> {
        (value.is_finite() && (0.0..=1.0).contains(&value)).then(|| Self(value.to_bits()))
    }

    /// Return the normalized floating-point value.
    pub fn get(self) -> f64 {
        f64::from_bits(self.0)
    }
}

/// One entry in a context menu a plugin asked the host to display.
///
/// The [`item_id`](Self::item_id) is assigned by the host for one popup and is the value to pass
/// to [`Plugin::execute_context_menu_item`]. The plugin's own `tag` is included for diagnostics;
/// it is not necessarily unique.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ContextMenuItem {
    /// Host-assigned id, unique within the containing popup.
    pub item_id: u32,
    /// Plugin-provided menu label.
    pub name: String,
    /// Plugin-provided command tag.
    pub tag: i32,
    /// Raw VST3 `IContextMenuItem::Flags` bits.
    pub flags: i32,
}

impl ContextMenuItem {
    /// Whether this entry is a separator.
    pub fn is_separator(&self) -> bool {
        self.flags & vst3::Steinberg::Vst::IContextMenuItem_::Flags_::kIsSeparator as i32 != 0
    }

    /// Whether this entry is disabled.
    pub fn is_disabled(&self) -> bool {
        self.flags & vst3::Steinberg::Vst::IContextMenuItem_::Flags_::kIsDisabled as i32 != 0
    }

    /// Whether this entry is checked.
    pub fn is_checked(&self) -> bool {
        self.flags & vst3::Steinberg::Vst::IContextMenuItem_::Flags_::kIsChecked as i32 != 0
    }

    /// Whether this entry begins a logical group.
    pub fn is_group_start(&self) -> bool {
        let group_start = vst3::Steinberg::Vst::IContextMenuItem_::Flags_::kIsGroupStart as i32;
        self.flags & group_start == group_start
    }

    /// Whether this entry ends a logical group.
    pub fn is_group_end(&self) -> bool {
        let group_end = vst3::Steinberg::Vst::IContextMenuItem_::Flags_::kIsGroupEnd as i32;
        self.flags & group_end == group_end
    }
}

/// An owned snapshot sent by a plug-in through VST3's data-exchange API.
///
/// The plug-in-owned exchange block is only valid during the controller callback. The host
/// copies it on a non-realtime thread, so values returned by
/// [`Plugin::take_data_exchange_blocks`] remain valid after that callback returns.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DataExchangeBlock {
    /// Host queue identifier assigned when the processor opened the queue.
    pub queue_id: u32,
    /// Processor-defined context identifier associated with the queue.
    pub user_context_id: u32,
    /// Queue-local block identifier.
    pub block_id: u32,
    /// Complete block payload.
    #[serde(with = "crate::process_isolation::state_codec")]
    pub data: Vec<u8>,
}

/// A control-plane action requested by a plugin through its host callbacks.
///
/// # Ordering
///
/// Notifications keep their order relative to each other, and so do the
/// [`ParameterEdit`]s from [`Plugin::take_parameter_edits`] — but the two streams are buffered
/// independently, so their relative order is not preserved. In particular, the
/// [`GroupEditStarted`](Self::GroupEditStarted) / [`GroupEditFinished`](Self::GroupEditFinished)
/// bracket cannot be correlated with the edits that fell inside it: treat it as "the plugin is
/// currently in a grouped gesture", not as a delimiter around specific parameter edits.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum HostNotification {
    /// The plugin requests a routing change. The host decides whether to apply it with
    /// `Plugin::set_bus_active`; draining this notification does not change bus state.
    BusActivationRequested {
        /// Audio or events.
        media_type: crate::audio::MediaType,
        /// Input or output.
        direction: crate::audio::BusDirection,
        /// Zero-based bus index.
        bus_index: i32,
        /// Requested activation state.
        active: bool,
    },
    /// The plugin changed whether its state needs saving.
    DirtyChanged(bool),
    /// The plugin asked the host to open an editor, optionally by view name.
    OpenEditorRequested {
        /// Requested view name, or `None` for the default editor.
        name: Option<String>,
    },
    /// The plugin began a grouped edit.
    GroupEditStarted,
    /// The plugin finished a grouped edit.
    GroupEditFinished,
    /// The plugin selected a different unit in its own UI.
    UnitSelectionChanged {
        /// Newly selected unit id.
        unit_id: i32,
    },
    /// A program list, or one program in it, changed in the plugin.
    ProgramListChanged {
        /// Program-list id.
        list_id: i32,
        /// Changed program, or `None` when the whole list changed.
        program_index: Option<i32>,
    },
    /// The plugin changed its bus/channel-to-unit assignments.
    UnitByBusChanged,
    /// The plugin began a bounded progress operation.
    ProgressStarted {
        /// Host-assigned progress operation id.
        id: u64,
        /// Kind of work the plugin is performing.
        kind: ProgressKind,
        /// Optional plugin-provided description.
        description: Option<String>,
    },
    /// The plugin updated an existing progress operation.
    ProgressUpdated {
        /// Host-assigned progress operation id.
        id: u64,
        /// Normalized progress in the inclusive `0.0..=1.0` range.
        value: ProgressValue,
    },
    /// The plugin finished an existing progress operation.
    ProgressFinished {
        /// Host-assigned progress operation id.
        id: u64,
    },
    /// The plugin populated a context menu and asked the host to display it.
    ///
    /// After showing the menu, call [`Plugin::execute_context_menu_item`] for the chosen entry,
    /// or [`Plugin::dismiss_context_menu`] if it was dismissed. Either call releases the
    /// plugin-owned menu targets retained for this popup.
    ContextMenuRequested {
        /// Host-assigned popup id.
        menu_id: u64,
        /// Parameter the menu belongs to, or `None` for a view-wide menu.
        parameter_id: Option<u32>,
        /// Horizontal popup coordinate in the plugin view.
        x: i32,
        /// Vertical popup coordinate in the plugin view.
        y: i32,
        /// Menu entries in display order.
        items: Vec<ContextMenuItem>,
    },
}

impl HostNotification {
    pub(crate) fn invalidates_unit_cache(&self) -> bool {
        matches!(
            self,
            Self::ProgramListChanged { .. } | Self::UnitByBusChanged
        )
    }
}

/// What a plugin asked the host to re-read, reported through `IComponentHandler::restartComponent`
/// and drained with [`Plugin::take_restart_flags`].
///
/// A plugin raises these when something about it changed behind the host's back — a preset load
/// that renamed its parameters, a mode switch that changed its latency, an oversampling toggle
/// that changed its bus layout. Poll this alongside [`Plugin::take_parameter_edits`] and respond
/// directly, or use [`Plugin::service_host_requests`] for lifecycle-sensitive changes:
///
/// - [`param_values_changed`](Self::param_values_changed) — re-read values with
///   [`Plugin::get_parameters`].
/// - [`param_titles_changed`](Self::param_titles_changed) — re-read the parameter list itself
///   (ids, names, ranges may all differ).
/// - [`latency_changed`](Self::latency_changed) — re-read [`Plugin::latency_samples`] and adjust
///   delay compensation. Requires stopping processing first, per the VST3 spec.
/// - [`io_changed`](Self::io_changed) — the bus layout changed; re-query
///   [`Plugin::bus_arrangements`] and reconfigure. Nothing is rebuilt for you.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RestartFlags(i32);

impl RestartFlags {
    /// Wrap the raw VST3 `RestartFlags` bitmask.
    pub(crate) fn from_bits(bits: i32) -> Self {
        Self(bits)
    }

    /// The raw VST3 bitmask (`Steinberg::Vst::RestartFlags`), for flags this type doesn't name.
    pub fn bits(self) -> i32 {
        self.0
    }

    /// True when the plugin raised no flags since the last drain.
    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    fn has(self, flag: i32) -> bool {
        self.0 & flag != 0
    }

    /// `kParamValuesChanged`: parameter *values* changed (e.g. a preset was loaded).
    pub fn param_values_changed(self) -> bool {
        self.has(vst3::Steinberg::Vst::RestartFlags_::kParamValuesChanged)
    }

    /// `kReloadComponent`: the component must be recreated by the outer host.
    pub fn reload_component(self) -> bool {
        self.has(vst3::Steinberg::Vst::RestartFlags_::kReloadComponent)
    }

    /// `kParamTitlesChanged`: the parameter list itself changed (ids, names, ranges, count).
    pub fn param_titles_changed(self) -> bool {
        self.has(vst3::Steinberg::Vst::RestartFlags_::kParamTitlesChanged)
    }

    /// `kLatencyChanged`: the plugin's reported latency changed.
    pub fn latency_changed(self) -> bool {
        self.has(vst3::Steinberg::Vst::RestartFlags_::kLatencyChanged)
    }

    /// `kIoChanged`: the plugin's bus configuration changed.
    pub fn io_changed(self) -> bool {
        self.has(vst3::Steinberg::Vst::RestartFlags_::kIoChanged)
    }

    /// `kMidiCCAssignmentChanged`: controller-to-parameter mappings changed.
    pub fn midi_cc_assignment_changed(self) -> bool {
        self.has(vst3::Steinberg::Vst::RestartFlags_::kMidiCCAssignmentChanged)
    }

    /// `kNoteExpressionChanged`: note-expression metadata changed.
    pub fn note_expression_changed(self) -> bool {
        self.has(vst3::Steinberg::Vst::RestartFlags_::kNoteExpressionChanged)
    }

    /// `kIoTitlesChanged`: bus names changed.
    pub fn io_titles_changed(self) -> bool {
        self.has(vst3::Steinberg::Vst::RestartFlags_::kIoTitlesChanged)
    }

    /// `kPrefetchableSupportChanged`: prefetch support changed.
    pub fn prefetchable_support_changed(self) -> bool {
        self.has(vst3::Steinberg::Vst::RestartFlags_::kPrefetchableSupportChanged)
    }

    /// `kRoutingInfoChanged`: routing metadata changed.
    pub fn routing_info_changed(self) -> bool {
        self.has(vst3::Steinberg::Vst::RestartFlags_::kRoutingInfoChanged)
    }

    /// `kKeyswitchChanged`: keyswitch metadata changed.
    pub fn keyswitch_changed(self) -> bool {
        self.has(vst3::Steinberg::Vst::RestartFlags_::kKeyswitchChanged)
    }

    /// `kParamIDMappingChanged`: processor/controller parameter-id mappings changed.
    pub fn param_id_mapping_changed(self) -> bool {
        self.has(vst3::Steinberg::Vst::RestartFlags_::kParamIDMappingChanged)
    }
}

/// How the plugin should run: real-time, read-ahead prefetch, or offline rendering.
/// Maps to VST3 `kRealtime` / `kPrefetch` / `kOffline`; plugins may switch quality or
/// look-ahead accordingly. Defaults to [`ProcessMode::Realtime`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum ProcessMode {
    /// Real-time / live processing (the default; `kRealtime`).
    #[default]
    Realtime,
    /// Real-time playback with data available ahead of the play cursor (`kPrefetch`).
    ///
    /// A plugin implementing VST3 `IPrefetchableSupport` may reject this mode when it reports
    /// that it is never, or not yet, prefetchable.
    Prefetch,
    /// Offline / non-real-time processing such as a render or bounce (`kOffline`).
    Offline,
}

/// VST3 plugin instance
#[allow(clippy::type_complexity)] // callback fields are Box<dyn Fn...>; intrinsic to the API
pub struct Plugin {
    // Internal state is hidden from public API
    pub(crate) info: PluginInfo,
    pub(crate) compatibility: Vec<crate::discovery::ClassCompatibility>,
    pub(crate) is_processing: bool,
    /// Configured sample rate (exposed via [`Plugin::sample_rate`]).
    pub(crate) sample_rate: f64,
    /// Configured max block size (exposed via [`Plugin::block_size`]).
    pub(crate) block_size: usize,
    pub(crate) audio_levels: Arc<Mutex<AudioLevels>>,
    pub(crate) parameter_change_callback: Option<Box<dyn Fn(u32, f64) + Send + 'static>>,
    pub(crate) audio_callback: Option<Box<dyn Fn(&AudioLevels) + Send + 'static>>,

    // These will be populated by the actual implementation
    pub(crate) internal: Option<Box<dyn PluginInternal>>,
}

/// Project position supplied to a plugin, independent of the current tempo.
/// Negative positions support preroll. `quarter_notes` must be finite.
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TransportPosition {
    /// Project sample position at the start of the next block.
    pub samples: i64,
    /// Musical position in quarter notes at the start of the next block.
    pub quarter_notes: f64,
}

// Internal trait for hiding implementation details
pub(crate) trait PluginInternal: Send {
    fn midi_controller_assignments(
        &self,
        _direction: crate::audio::BusDirection,
    ) -> Result<Vec<crate::midi::MidiControllerAssignment>> {
        Ok(Vec::new())
    }
    fn send_midi_controller_at(
        &mut self,
        _bus: i32,
        _channel: MidiChannel,
        _controller: crate::midi::MidiController,
        _value: f64,
        _offset: i32,
    ) -> Result<()> {
        Ok(())
    }
    fn notify_live_midi_controller(
        &mut self,
        _bus: i32,
        _channel: MidiChannel,
        _controller: crate::midi::MidiController,
    ) -> Result<bool> {
        Ok(false)
    }
    fn send_live_midi_event(&mut self, event: MidiEvent) -> Result<()> {
        self.send_midi_event(event)
    }
    fn keyswitches(
        &self,
        _bus: i32,
        _channel: MidiChannel,
    ) -> Result<Vec<crate::midi::KeyswitchInfo>> {
        Ok(Vec::new())
    }

    fn set_transport_position(&mut self, _position: TransportPosition) -> Result<()> {
        Ok(())
    }
    fn transport_position(&self) -> Result<TransportPosition> {
        Ok(TransportPosition::default())
    }
    fn set_transport_state(&mut self, _state: TransportState) -> Result<()> {
        Err(Error::Other(
            "runtime transport mutation is not supported for this plugin".to_string(),
        ))
    }
    fn transport_state(&self) -> Result<TransportState> {
        Ok(TransportState::default())
    }
    fn continuous_time_samples(&self) -> Result<i64> {
        Ok(0)
    }
    fn set_recording(&mut self, _recording: bool) -> Result<()> {
        Err(Error::Other(
            "runtime transport mutation is not supported for this plugin".to_string(),
        ))
    }
    fn set_cycle(&mut self, _active: bool, _cycle: Option<TransportCycle>) -> Result<()> {
        Err(Error::Other(
            "runtime transport mutation is not supported for this plugin".to_string(),
        ))
    }
    fn set_bar_position(&mut self, _bar_position_music: Option<f64>) -> Result<()> {
        Err(Error::Other(
            "runtime transport mutation is not supported for this plugin".to_string(),
        ))
    }

    fn set_parameter(&mut self, id: u32, value: f64) -> Result<()>;
    /// Schedule a parameter change at a sample offset within the next process block.
    /// Defaults to a block-start change (ignores the offset) for implementations that don't
    /// support sample-accurate scheduling.
    fn set_parameter_at(&mut self, id: u32, value: f64, _sample_offset: i32) -> Result<()> {
        self.set_parameter(id, value)
    }
    /// Queue automation for the processor without touching `IEditController`.
    ///
    /// Audio callbacks use this path because controller methods belong to the main-thread
    /// domain. Implementations without a split component/controller path may fall back to the
    /// ordinary setter.
    fn queue_processor_parameter_at(
        &mut self,
        id: u32,
        value: f64,
        sample_offset: i32,
    ) -> Result<()> {
        self.set_parameter_at(id, value, sample_offset)
    }
    /// Queue a bounded, validated batch of sample-accurate parameter changes atomically.
    fn set_parameter_batch(&mut self, changes: &[ParameterChange]) -> Result<()> {
        for change in changes {
            self.set_parameter_at(change.id, change.value, change.sample_offset)?;
        }
        Ok(())
    }
    fn get_parameter(&self, id: u32) -> Result<f64>;
    fn get_all_parameters(&self) -> Result<Vec<Parameter>>;
    fn format_parameter(&self, id: u32, normalized: f64) -> Result<String>;
    fn parse_parameter(&self, _id: u32, _text: &str) -> Result<f64> {
        Err(Error::Other(
            "parameter text parsing is not supported for this plugin".to_string(),
        ))
    }
    fn process(&mut self, buffers: &mut AudioBuffers) -> Result<()>;
    /// Query the current per-bus channel counts and activation state.
    fn audio_bus_layout(&self) -> Result<AudioBusLayout> {
        Err(Error::Other(
            "bus-aware audio processing is not supported for this plugin".to_string(),
        ))
    }
    /// Process buffers while preserving VST3 bus boundaries.
    fn process_buses(&mut self, _buffers: &mut BusAudioBuffers) -> Result<()> {
        Err(Error::Other(
            "bus-aware audio processing is not supported for this plugin".to_string(),
        ))
    }
    /// Process borrowed planar audio buffers.
    ///
    /// Default implementation validates against [`Self::audio_bus_layout`] and delegates to
    /// [`Self::process_buses`] for backends that marshal audio over owned buffers (such as
    /// process isolation). In-process [`PluginImpl`] overrides this with the prepared engine.
    fn process_planar(&mut self, buffers: &mut PlanarAudioBuffers<'_, '_, '_>) -> Result<()> {
        let layout = self.audio_bus_layout()?;
        validate_planar_buffers_against_layout(&layout, buffers)?;
        let mut owned = BusAudioBuffers::new(&layout, buffers.num_samples, 44100.0);
        for (dst_bus, src_bus) in owned.inputs.iter_mut().zip(buffers.inputs.iter()) {
            if src_bus.active {
                for (dst, src) in dst_bus.channels.iter_mut().zip(src_bus.channels.iter()) {
                    dst[..buffers.num_samples].copy_from_slice(&src[..buffers.num_samples]);
                }
            }
        }
        self.process_buses(&mut owned)?;
        for (dst_bus, src_bus) in buffers.outputs.iter_mut().zip(owned.outputs.iter()) {
            if dst_bus.active {
                for (dst, src) in dst_bus.channels.iter_mut().zip(src_bus.channels.iter()) {
                    dst[..buffers.num_samples].copy_from_slice(&src[..buffers.num_samples]);
                }
            } else {
                for dst in dst_bus.channels.iter_mut() {
                    let count = buffers.num_samples.min(dst.len());
                    dst[..count].fill(0.0);
                }
            }
        }
        Ok(())
    }
    /// Process borrowed planar audio buffers in place when the active layout matches.
    ///
    /// Default implementation validates in-place compatibility against [`Self::audio_bus_layout`]
    /// and delegates through [`Self::process_buses`]; in-process [`PluginImpl`] overrides this
    /// with true zero-copy in-place processing when compatible.
    fn process_planar_in_place(
        &mut self,
        buffers: &mut PlanarInPlaceBuffers<'_, '_, '_>,
    ) -> Result<()> {
        let layout = self.audio_bus_layout()?;
        validate_planar_in_place_against_layout(&layout, buffers)?;
        let mut owned = BusAudioBuffers::new(&layout, buffers.num_samples, 44100.0);
        for (bus_idx, src_bus) in buffers.buses.iter().enumerate() {
            if src_bus.active {
                for (dst, src) in owned.inputs[bus_idx]
                    .channels
                    .iter_mut()
                    .zip(src_bus.channels.iter())
                {
                    dst[..buffers.num_samples].copy_from_slice(&src[..buffers.num_samples]);
                }
            }
        }
        let aux_start = buffers.buses.len();
        for (offset, src_bus) in buffers.aux_inputs.iter().enumerate() {
            if src_bus.active {
                for (dst, src) in owned.inputs[aux_start + offset]
                    .channels
                    .iter_mut()
                    .zip(src_bus.channels.iter())
                {
                    dst[..buffers.num_samples].copy_from_slice(&src[..buffers.num_samples]);
                }
            }
        }
        self.process_buses(&mut owned)?;
        for (dst_bus, src_bus) in buffers.buses.iter_mut().zip(owned.outputs.iter()) {
            if dst_bus.active {
                for (dst, src) in dst_bus.channels.iter_mut().zip(src_bus.channels.iter()) {
                    dst[..buffers.num_samples].copy_from_slice(&src[..buffers.num_samples]);
                }
            } else {
                for dst in dst_bus.channels.iter_mut() {
                    let count = buffers.num_samples.min(dst.len());
                    dst[..count].fill(0.0);
                }
            }
        }
        Ok(())
    }
    /// Whether the active audio bus layout and sample precision currently support zero-copy
    /// in-place processing.
    fn supports_in_place_processing(&self) -> bool {
        false
    }
    /// Query live event (MIDI) input/output bus topology.
    fn event_bus_layout(&self) -> Result<EventBusLayout> {
        Ok(EventBusLayout::default())
    }
    /// Query complete live audio + event bus topology.
    fn bus_topology(&self) -> Result<PluginBusTopology> {
        let event = self.event_bus_layout()?;
        let audio = self.audio_bus_layout().unwrap_or(AudioBusLayout {
            inputs: Vec::new(),
            outputs: Vec::new(),
        });
        let arrangements = self.bus_arrangements().ok();
        let map_audio =
            |buses: Vec<AudioBusConfig>, arrs: Option<&[crate::audio::SpeakerArrangement]>| {
                buses
                    .into_iter()
                    .enumerate()
                    .map(|(index, bus)| crate::audio::AudioBusInfo {
                        index,
                        name: String::new(),
                        channel_count: bus.channel_count,
                        bus_type: if index == 0 {
                            crate::audio::BusType::Main
                        } else {
                            crate::audio::BusType::Aux
                        },
                        flags: 0,
                        active: bus.active,
                        arrangement: arrs
                            .and_then(|list| list.get(index).copied())
                            .unwrap_or(crate::audio::SpeakerArrangement::EMPTY),
                    })
                    .collect()
            };
        Ok(PluginBusTopology {
            audio_inputs: map_audio(
                audio.inputs,
                arrangements.as_ref().map(|a| a.inputs.as_slice()),
            ),
            audio_outputs: map_audio(
                audio.outputs,
                arrangements.as_ref().map(|a| a.outputs.as_slice()),
            ),
            event_inputs: event.inputs,
            event_outputs: event.outputs,
        })
    }
    /// Query live control/DSP capability and hosting-mode metadata.
    fn capabilities(&self) -> Result<PluginCapabilities> {
        Ok(PluginCapabilities {
            hosting_mode: HostingMode::InProcess,
            controller_architecture: ControllerArchitecture::ProcessorOnly,
            supports_independent_controller: false,
            has_connection_point: false,
            supports_control_link: self.control_link().is_some(),
            sample_precision: SamplePrecision::F32,
            supports_f32: true,
            supports_f64: false,
            supports_in_place_processing: self.supports_in_place_processing(),
            editor_probe_policy: self.editor_probe_policy(),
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
    /// Return refreshed live [`PluginInfo`] when maintained by the implementation.
    fn live_info(&self) -> Option<PluginInfo> {
        None
    }
    /// Refresh cached metadata from the live component/processor (e.g. after IO restart).
    fn refresh_live_metadata(&mut self) -> Result<()> {
        Ok(())
    }
    /// Observed editor capability without creating a speculative view.
    fn editor_capability(&self) -> EditorCapability {
        if self.is_editor_open() || self.has_editor() {
            EditorCapability::Supported
        } else {
            EditorCapability::Unsupported
        }
    }
    /// Editor probe policy configured for this plugin instance.
    fn editor_probe_policy(&self) -> EditorProbePolicy {
        EditorProbePolicy::ProbeOnLoad
    }
    /// Re-run `setupProcessing` for a new sample rate / block size. Defaults to unsupported
    /// for implementations that don't support it.
    fn reconfigure(&mut self, _sample_rate: f64, _block_size: usize) -> Result<()> {
        Err(Error::Other(
            "runtime reconfigure is not supported for this plugin".to_string(),
        ))
    }
    /// Switch the plugin's process mode (real-time vs offline), re-running `setupProcessing`.
    /// Defaults to unsupported for implementations that don't support it.
    fn set_process_mode(&mut self, _mode: crate::plugin::ProcessMode) -> Result<()> {
        Err(Error::Other(
            "process mode switching is not supported for this plugin".to_string(),
        ))
    }
    /// Query each audio bus's current speaker arrangement. Defaults to unsupported.
    fn bus_arrangements(&self) -> Result<crate::audio::BusArrangements> {
        Err(Error::Other(
            "bus arrangement query is not supported for this plugin".to_string(),
        ))
    }
    /// Request specific speaker arrangements for the audio buses (re-runs `setupProcessing`).
    /// Defaults to unsupported for implementations that don't support it.
    fn set_bus_arrangements(
        &mut self,
        _inputs: &[crate::audio::SpeakerArrangement],
        _outputs: &[crate::audio::SpeakerArrangement],
    ) -> Result<()> {
        Err(Error::Other(
            "bus arrangement negotiation is not supported for this plugin".to_string(),
        ))
    }
    /// Activate or deactivate a single bus (`IComponent::activateBus`). Defaults to
    /// unsupported.
    fn set_bus_active(
        &mut self,
        _media_type: crate::audio::MediaType,
        _direction: crate::audio::BusDirection,
        _bus_index: i32,
        _active: bool,
    ) -> Result<()> {
        Err(Error::Other(
            "bus activation is not supported for this plugin".to_string(),
        ))
    }
    /// Update the transport tempo (BPM) advertised in the host `ProcessContext`, taking effect
    /// on the next processed block. The caller validates `bpm > 0`. Defaults to unsupported
    /// (overridden by the in-process and isolated implementations).
    fn set_tempo(&mut self, _bpm: f64) -> Result<()> {
        Err(Error::Other(
            "runtime transport mutation is not supported for this plugin".to_string(),
        ))
    }
    /// Update the transport time signature advertised in the host `ProcessContext`, taking
    /// effect on the next processed block. The caller validates the numerator/denominator.
    /// Defaults to unsupported.
    fn set_time_signature(&mut self, _numerator: i32, _denominator: i32) -> Result<()> {
        Err(Error::Other(
            "runtime transport mutation is not supported for this plugin".to_string(),
        ))
    }
    /// Toggle the transport playing state (`kPlaying`) in the host `ProcessContext`, taking
    /// effect on the next processed block. Defaults to unsupported.
    fn set_playing(&mut self, _playing: bool) -> Result<()> {
        Err(Error::Other(
            "runtime transport mutation is not supported for this plugin".to_string(),
        ))
    }
    fn send_midi_event(&mut self, event: MidiEvent) -> Result<()>;
    /// Schedule a MIDI event at a sample offset within the next process block.
    /// Defaults to a block-start event (ignores the offset) for implementations that don't
    /// support sample-accurate scheduling.
    fn send_midi_event_at(&mut self, event: MidiEvent, _sample_offset: i32) -> Result<()> {
        self.send_midi_event(event)
    }
    /// Send a key-based VST3 note-on carrying an explicit tuning offset in cents.
    fn send_midi_note_tuned_at(
        &mut self,
        _note: u8,
        _velocity: u8,
        _channel: MidiChannel,
        _tuning_cents: f32,
        _sample_offset: i32,
    ) -> Result<()> {
        Err(Error::Other(
            "tuned note-on events are not supported for this plugin".to_string(),
        ))
    }
    /// Send a fully owned VST3 event.
    fn send_plugin_event(&mut self, _event: PluginEvent) -> Result<()> {
        Err(Error::Other(
            "owned VST3 events are not supported for this plugin".to_string(),
        ))
    }
    /// Reserve SysEx buffers for [`Self::send_sysex_from_slice_at`]. Defaults to reserving
    /// nothing, for implementations whose slice path allocates anyway.
    fn reserve_sysex(&mut self, _messages: usize, _bytes: usize) -> Result<()> {
        Ok(())
    }
    /// Bound the processor's input parameter pool. Defaults to doing nothing, for
    /// implementations whose input path does not run in this process.
    fn reserve_input_parameters(&mut self, _queues: usize, _points: usize) -> Result<()> {
        Ok(())
    }
    /// Input parameter writes refused by the bounded pool. Defaults to 0.
    fn input_parameter_refusals(&self) -> u64 {
        0
    }
    /// Pending host parameter changes dropped because the pending queue was full. Defaults to 0.
    fn dropped_parameter_changes(&self) -> u64 {
        0
    }
    /// Bound the processor's output parameter pool. Defaults to doing nothing, for
    /// implementations whose output path does not run in this process.
    fn reserve_output_parameters(&mut self, _queues: usize, _points: usize) -> Result<()> {
        Ok(())
    }
    /// Output parameter writes refused by the bounded pool. Defaults to 0.
    fn output_parameter_refusals(&self) -> u64 {
        0
    }
    /// Deliver staged processor output feedback and deferred audio-thread parameter updates to
    /// `IEditController` on the control thread. Defaults to 0.
    fn service_controller_feedback(&self) -> usize {
        0
    }
    /// Independent host observer drain of coalesced processor-originated output parameter changes.
    fn drain_output_parameter_changes(&self) -> Vec<(u32, f64)> {
        Vec::new()
    }
    /// Drain coalesced latest values for one mirror source.
    fn drain_parameter_mirror(
        &self,
        _source: ParameterFeedbackSource,
    ) -> Vec<ParameterMirrorEntry> {
        Vec::new()
    }
    /// Latest current-revision mirrored value for `id` across sources.
    fn latest_parameter_value(&self, _id: u32) -> Option<ParameterMirrorEntry> {
        None
    }
    /// Latest current-revision mirrored value for `id` in one specific source.
    fn latest_parameter_value_for(
        &self,
        _source: ParameterFeedbackSource,
        _id: u32,
    ) -> Option<ParameterMirrorEntry> {
        None
    }
    /// Overflow and revision statistics for the bounded parameter mirror.
    fn parameter_mirror_stats(&self) -> ParameterMirrorStats {
        ParameterMirrorStats::default()
    }
    /// Have `process` move the editor's gesture log into a buffer of `capacity`. Defaults to
    /// doing nothing, for implementations whose `process` does not run in this process; their
    /// gestures stay with [`Self::take_parameter_edits`].
    fn capture_parameter_edits(&mut self, _capacity: usize) -> Result<()> {
        Ok(())
    }
    /// Hand `each` the gestures `process` captured, oldest first. Defaults to none.
    fn drain_heard_parameter_edits(&mut self, _each: &mut dyn FnMut(i32, &ParameterEdit)) -> usize {
        0
    }
    /// Gestures lost at the log's cap or past the capture's buffer. Defaults to 0.
    fn parameter_edit_refusals(&self) -> u64 {
        0
    }
    /// The control-thread half reachable without the plugin. Defaults to none.
    fn control_link(&self) -> Option<ControlLink> {
        None
    }
    /// Queue a copy of a SysEx message. Defaults to an owned copy through
    /// [`Self::send_plugin_event`], which allocates.
    fn send_sysex_from_slice_at(&mut self, bytes: &[u8], sample_offset: i32) -> bool {
        self.send_plugin_event(PluginEvent::sysex(bytes.to_vec()).at(sample_offset))
            .is_ok()
    }
    /// Silence all notes currently tracked by the implementation.
    fn midi_panic(&mut self) -> Result<()> {
        for i in 0..16 {
            if let Some(channel) = MidiChannel::from_index(i) {
                for controller in [123, 120, 121] {
                    self.send_midi_event(MidiEvent::ControlChange {
                        channel,
                        controller,
                        value: 0,
                    })?;
                }
            }
        }
        Ok(())
    }
    /// Start a note and return a per-voice [`NoteId`] for targeting note-expression. Default:
    /// unsupported, for implementations that don't support per-note expression.
    fn note_on(
        &mut self,
        _channel: MidiChannel,
        _note: u8,
        _velocity: u8,
        _sample_offset: i32,
    ) -> Result<crate::midi::NoteId> {
        Err(Error::Other(
            "per-note expression is not supported for this plugin".to_string(),
        ))
    }
    /// Start a note with an explicit tuning offset in cents and return a per-voice [`NoteId`].
    fn note_on_tuned(
        &mut self,
        channel: MidiChannel,
        note: u8,
        velocity: u8,
        tuning_cents: f32,
        sample_offset: i32,
    ) -> Result<crate::midi::NoteId> {
        if tuning_cents == 0.0 {
            self.note_on(channel, note, velocity, sample_offset)
        } else {
            Err(Error::Other(
                "tuned per-voice note-on is not supported for this plugin".to_string(),
            ))
        }
    }
    /// Release a note started with [`Self::note_on`]. Default: unsupported.
    fn note_off(&mut self, _id: crate::midi::NoteId, _sample_offset: i32) -> Result<()> {
        Err(Error::Other(
            "per-note expression is not supported for this plugin".to_string(),
        ))
    }
    /// Send a per-note expression value (normalized 0..1) for a voice. Default: unsupported.
    fn send_note_expression(
        &mut self,
        _id: crate::midi::NoteId,
        _kind: crate::midi::NoteExpressionType,
        _value: f64,
        _sample_offset: i32,
    ) -> Result<()> {
        Err(Error::Other(
            "per-note expression is not supported for this plugin".to_string(),
        ))
    }
    /// Enumerate the per-note expressions the plugin advertises (`INoteExpressionController`).
    /// Defaults to empty.
    fn note_expressions(
        &self,
        _bus: i32,
        _channel: i16,
    ) -> Result<Vec<crate::midi::NoteExpressionInfo>> {
        Ok(Vec::new())
    }
    fn start_processing(&mut self) -> Result<()>;
    fn stop_processing(&mut self) -> Result<()>;
    /// Reset DSP processing (`setProcessing(0)` then `setProcessing(1)`) and clear tracked note
    /// obligations without calling control-thread-only `IComponent::setActive`.
    fn reset_processing(&mut self) -> Result<()> {
        Err(Error::Other(
            "DSP reset is not supported for this plugin".to_string(),
        ))
    }
    /// Number of deferred note-off obligations currently waiting for event-queue capacity.
    fn pending_note_releases(&self) -> usize {
        0
    }
    fn has_editor(&self) -> bool;
    fn open_editor(&mut self, parent: *mut std::ffi::c_void) -> Result<()>;
    fn close_editor(&mut self) -> Result<()>;
    fn get_editor_size(&self) -> Result<(i32, i32)>;
    /// Whether an in-process editor view is currently attached to a host window.
    fn is_editor_open(&self) -> bool {
        false
    }
    /// Query the attached editor's size without creating a view.
    fn attached_editor_size(&self) -> Result<Option<(i32, i32)>> {
        Ok(None)
    }
    /// Query the attached editor's resize support without creating a view.
    fn attached_editor_can_resize(&self) -> Option<bool> {
        None
    }
    /// Whether the editor accepts host-driven size changes.
    fn editor_can_resize(&self) -> bool {
        false
    }
    /// Ask the open editor to accept a host-driven size change. The returned size includes any
    /// constraint adjustment made by the plugin.
    fn resize_editor(&mut self, _width: i32, _height: i32) -> Result<(i32, i32)> {
        Err(Error::Other("plugin editor is not resizable".to_string()))
    }
    /// Set the editor's logical-to-physical content scale. Returns `false` when the view does not
    /// implement `IPlugViewContentScaleSupport`.
    fn set_editor_scale_factor(&mut self, _factor: f32) -> Result<bool> {
        Ok(false)
    }
    /// Service the Linux `IRunLoop` registrations the plugin's editor made
    /// (fire due timers, dispatch ready file descriptors). No-op by default
    /// (non-Linux, or process isolation where the editor isn't bridged).
    fn service_run_loop(&mut self) {}
    fn get_parameter_changes(&self) -> Vec<(u32, f64)>;
    /// Drain the ordered parameter-edit gesture log (begin/change/end) the plugin's editor
    /// reported since the last call. Defaults to empty for implementations that don't capture
    /// gestures.
    fn take_parameter_edits(&mut self) -> Vec<ParameterEdit> {
        Vec::new()
    }
    /// Drain ordered requests reported through `IComponentHandler2`.
    fn take_host_notifications(&mut self) -> Vec<HostNotification> {
        Vec::new()
    }
    /// Dispatch any main-thread data-exchange blocks to the controller and drain owned host
    /// snapshots. Background-dispatched queues are copied into the same bounded snapshot sink.
    fn take_data_exchange_blocks(&mut self) -> Vec<DataExchangeBlock> {
        Vec::new()
    }
    /// Execute one entry from a pending plugin context-menu popup.
    fn execute_context_menu_item(&mut self, _menu_id: u64, _item_id: u32) -> Result<()> {
        Err(Error::Other(
            "plugin context menus are not supported".to_string(),
        ))
    }
    /// Dismiss a pending plugin context-menu popup without choosing an entry.
    fn dismiss_context_menu(&mut self, _menu_id: u64) -> Result<()> {
        Err(Error::Other(
            "plugin context menus are not supported".to_string(),
        ))
    }
    /// Take the `restartComponent` flags the plugin has raised since the last call. Defaults to
    /// empty for implementations that don't record them.
    fn take_restart_flags(&mut self) -> RestartFlags {
        RestartFlags::default()
    }
    /// Leave stale controller-derived tables for [`Self::take_cache_rebuild`]. Defaults to
    /// nothing, for implementations that keep no tables.
    fn defer_cache_rebuilds(&mut self) {}
    /// Take the stale tables for a rebuild off the caller's lock. Defaults to none.
    fn take_cache_rebuild(&mut self) -> Option<CacheRebuild> {
        None
    }
    /// Install tables a rebuild built. Defaults to handing them back.
    fn install_caches(&mut self, built: BuiltCaches) -> ReplacedCaches {
        built.into()
    }
    /// Drain and service restart requests which require a component lifecycle transition.
    fn service_host_requests(&mut self) -> Result<RestartFlags> {
        Ok(self.take_restart_flags())
    }
    /// Take the MIDI events the plugin has emitted since the last call. Defaults to empty
    /// for implementations that don't capture output MIDI.
    fn take_output_events(&self) -> Vec<PluginEvent> {
        Vec::new()
    }
    /// A lock-free handle for draining emitted MIDI from another thread. Defaults to `None`
    /// for implementations without a shared in-process queue (e.g. process isolation).
    fn output_midi_handle(&self) -> Option<OutputMidiConsumer> {
        None
    }
    fn output_event_handle(&self) -> Option<OutputEventConsumer> {
        None
    }
    /// Enumerate the plugin's units and their program lists (`IUnitInfo`). Defaults to empty
    /// for implementations that don't query it.
    fn get_units(&self) -> Result<Vec<PluginUnit>> {
        Ok(Vec::new())
    }
    /// Select a program in a unit's program list. Defaults to unsupported (e.g. plugins
    /// without `IUnitInfo`); implementations resolve the unit's program-change parameter and
    /// set it to the index's normalized value.
    fn select_program(&mut self, _unit_id: i32, _program_index: i32) -> Result<()> {
        Err(Error::Other(
            "program selection is not supported for this plugin".to_string(),
        ))
    }
    fn selected_unit(&self) -> Result<Option<i32>> {
        Ok(None)
    }
    fn select_unit(&mut self, _unit_id: i32) -> Result<()> {
        Err(Error::Other(
            "unit selection is not supported for this plugin".to_string(),
        ))
    }
    fn program_pitch_names(
        &self,
        _program_list_id: i32,
        _program_index: i32,
    ) -> Result<Vec<ProgramPitchName>> {
        Ok(Vec::new())
    }
    fn get_program_data(
        &self,
        _program_list_id: i32,
        _program_index: i32,
    ) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
    fn set_program_data(
        &mut self,
        _program_list_id: i32,
        _program_index: i32,
        _data: &[u8],
    ) -> Result<()> {
        Err(Error::Other(
            "program data is not supported for this plugin".to_string(),
        ))
    }
    fn get_unit_data(&self, _unit_id: i32) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
    fn set_unit_data(&mut self, _unit_id: i32, _data: &[u8]) -> Result<()> {
        Err(Error::Other(
            "unit data is not supported for this plugin".to_string(),
        ))
    }
    fn begin_host_edit(&mut self, _parameter_id: u32) -> Result<()> {
        Err(Error::Other(
            "host edit sessions are not supported for this plugin".to_string(),
        ))
    }
    fn end_host_edit(&mut self, _parameter_id: u32) -> Result<()> {
        Err(Error::Other(
            "host edit sessions are not supported for this plugin".to_string(),
        ))
    }
    fn send_midi_learn(&mut self, _bus: i32, _channel: i16, _controller: u16) -> Result<()> {
        Err(Error::Other(
            "MIDI learn is not supported for this plugin".to_string(),
        ))
    }
    fn set_automation_state(&mut self, _state: AutomationState) -> Result<()> {
        Err(Error::Other(
            "automation state is not supported for this plugin".to_string(),
        ))
    }
    /// Ask the controller to map a parameter id from a plugin class it replaces.
    fn remap_parameter_id(&self, _old_plugin_uid: &str, _old_param_id: u32) -> Result<Option<u32>> {
        Ok(None)
    }
    /// Processing latency in samples (`IAudioProcessor::getLatencySamples`). Defaults to 0.
    fn latency_samples(&self) -> u32 {
        0
    }
    /// Tail length in samples (`IAudioProcessor::getTailSamples`). Defaults to 0.
    fn tail_samples(&self) -> u32 {
        0
    }
    /// Resolve a MIDI controller `(bus, channel, cc)` to a parameter id via `IMidiMapping`.
    /// Defaults to `None` (plugin doesn't implement the interface, or no mapping).
    fn midi_cc_to_parameter(&self, _bus: i32, _channel: i16, _cc: u16) -> Option<u32> {
        None
    }
    /// Resolve a unit to its program-change parameter and program count. Defaults to `None`.
    fn program_change_parameter(&self, _unit_id: i32) -> Option<(u32, i32)> {
        None
    }
    /// Serialize the plugin's current state to an opaque byte blob.
    fn save_state(&self) -> Result<Vec<u8>> {
        Err(Error::Other(
            "state save/restore is not supported".to_string(),
        ))
    }
    /// Restore the plugin's state from a blob previously returned by [`Self::save_state`],
    /// telling the plugin what kind of restore this is via the stream's attributes.
    ///
    /// This is the method implementors override; [`Self::load_state`] is the project-restore
    /// shorthand that delegates here.
    fn load_state_with_context(&mut self, _data: &[u8], _context: &StateContext) -> Result<()> {
        Err(Error::Other(
            "state save/restore is not supported".to_string(),
        ))
    }
    /// Restore the plugin's state from a blob previously returned by [`Self::save_state`],
    /// as a project/session restore ([`StateContext::Project`]).
    fn load_state(&mut self, data: &[u8]) -> Result<()> {
        self.load_state_with_context(data, &StateContext::Project)
    }
    /// OS process id of the isolated helper, if this plugin runs out-of-process.
    fn helper_pid(&self) -> Option<u32> {
        None
    }
    /// Number of times this plugin has been recovered (respawned + reloaded). Defaults to 0
    /// for non-isolated plugins.
    fn recovery_count(&self) -> u64 {
        0
    }
    /// Recover from a crashed isolated helper by respawning and reloading. Only meaningful
    /// for process-isolated plugins.
    fn recover(&mut self) -> Result<()> {
        Err(Error::Other(
            "recovery is only supported for process-isolated plugins".to_string(),
        ))
    }
    /// The size the plugin's editor has requested (via `IPlugFrame`) since the last poll.
    fn take_editor_resize_request(&self) -> Option<(i32, i32)> {
        None
    }
    /// Total output audio channels across the plugin's output buses. Defaults to 2.
    fn output_channel_count(&self) -> usize {
        2
    }
}

impl Plugin {
    fn sync_live_info(&mut self) {
        if let Some(info) = self.internal.as_ref().and_then(|i| i.live_info()) {
            self.info = info;
        }
    }

    /// Get plugin information
    pub fn info(&self) -> &PluginInfo {
        &self.info
    }

    /// Query the plugin's live event (MIDI) input and output bus topology.
    ///
    /// Preserves every VST3 event bus index along with its live name, channel count, bus role
    /// (`Main` vs `Aux`), raw flags, and current activation state. Re-query after
    /// [`Self::set_bus_active`] or [`Self::service_host_requests`] (on `kIoChanged` /
    /// `kIoTitlesChanged`).
    pub fn event_bus_layout(&self) -> Result<EventBusLayout> {
        self.internal
            .as_ref()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .event_bus_layout()
    }

    /// Query the plugin's complete live audio and event bus topology.
    ///
    /// Combines per-bus live audio metadata (names, roles, speaker arrangements, activation)
    /// and live event bus metadata without altering existing [`Self::audio_bus_layout`] or
    /// [`Self::bus_arrangements`] APIs.
    pub fn bus_topology(&self) -> Result<PluginBusTopology> {
        self.internal
            .as_ref()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .bus_topology()
    }

    /// Query live control/DSP capability and hosting-mode metadata without exposing raw COM
    /// pointers.
    pub fn capabilities(&self) -> Result<PluginCapabilities> {
        self.internal
            .as_ref()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .capabilities()
    }

    /// Build an owned live metadata snapshot (identity, bus topology, and capabilities).
    ///
    /// Call [`Self::refresh_metadata`] when you also want [`Self::info`] updated in place
    /// after an IO restart or reconfiguration.
    pub fn metadata(&self) -> Result<PluginMetadata> {
        let internal = self
            .internal
            .as_ref()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?;
        let info = internal.live_info().unwrap_or_else(|| self.info.clone());
        let topology = internal.bus_topology()?;
        let capabilities = internal.capabilities()?;
        Ok(PluginMetadata {
            info,
            topology,
            capabilities,
        })
    }

    /// Refresh live metadata from the plugin after reconfiguration or IO restarts, updating
    /// [`Self::info`] in place and returning the fresh owned [`PluginMetadata`] snapshot.
    pub fn refresh_metadata(&mut self) -> Result<PluginMetadata> {
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .refresh_live_metadata()?;
        self.sync_live_info();
        self.metadata()
    }

    /// Observed editor availability without triggering a speculative `createView`.
    ///
    /// Under [`EditorProbePolicy::Lazy`], returns [`EditorCapability::Unprobed`] when an edit
    /// controller exists but no view has been opened yet, transitioning to
    /// [`EditorCapability::Supported`] after a successful [`Self::open_editor`] or
    /// [`EditorCapability::Unsupported`] if `createView` returns null.
    pub fn editor_capability(&self) -> EditorCapability {
        self.internal
            .as_ref()
            .map_or(EditorCapability::Unsupported, |i| i.editor_capability())
    }

    /// Editor probe policy active for this loaded plugin.
    pub fn editor_probe_policy(&self) -> EditorProbePolicy {
        self.internal
            .as_ref()
            .map_or(EditorProbePolicy::ProbeOnLoad, |i| i.editor_probe_policy())
    }

    /// Whether the plugin's current active audio bus layout and negotiated sample precision
    /// support zero-copy in-place processing via [`Self::process_planar_in_place`].
    pub fn supports_in_place_processing(&self) -> bool {
        self.internal
            .as_ref()
            .is_some_and(|i| i.supports_in_place_processing())
    }

    /// Current/retired class-id replacement mappings advertised by this plug-in.
    ///
    /// These come from `moduleinfo.json` when present, otherwise from the factory's optional
    /// `IPluginCompatibility` class.
    pub fn class_compatibility(&self) -> &[crate::discovery::ClassCompatibility] {
        &self.compatibility
    }

    /// Retired class ids which this loaded audio class replaces.
    pub fn replaced_class_ids(&self) -> &[String] {
        self.compatibility
            .iter()
            .find(|mapping| {
                crate::internal::utils::class_uid_matches(&mapping.new_class_id, &self.info.uid)
            })
            .map_or(&[], |mapping| mapping.old_class_ids.as_slice())
    }

    /// The sample rate (Hz) this plugin was configured with at load.
    pub fn sample_rate(&self) -> f64 {
        self.sample_rate
    }

    /// The maximum block size (frames per `process_audio` call) configured at load.
    pub fn block_size(&self) -> usize {
        self.block_size
    }

    /// Reconfigure the plugin for a new sample rate and/or maximum block size, re-running the
    /// plugin's `setupProcessing` and rebuilding its audio buffers.
    ///
    /// Use this when the audio device's sample rate changes mid-session instead of reloading.
    /// The plugin must **not** be processing: call [`Self::stop_processing`] first, reconfigure,
    /// then [`Self::start_processing`] again. Returns an error if called while processing, or
    /// on an invalid sample rate / zero block size. Works both in-process and across process
    /// isolation.
    pub fn reconfigure(&mut self, sample_rate: f64, block_size: usize) -> Result<()> {
        if self.is_processing {
            return Err(Error::Other(
                "cannot reconfigure while processing; call stop_processing() first".to_string(),
            ));
        }
        if !(sample_rate.is_finite() && sample_rate > 0.0) {
            return Err(Error::InvalidParameter(format!(
                "sample rate must be finite and positive, got {sample_rate}"
            )));
        }
        if block_size == 0 || block_size > i32::MAX as usize {
            return Err(Error::InvalidParameter(format!(
                "block size must be in 1..={}, got {block_size}",
                i32::MAX
            )));
        }

        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .reconfigure(sample_rate, block_size)?;

        self.sample_rate = sample_rate;
        self.block_size = block_size;
        self.sync_live_info();
        Ok(())
    }

    /// Switch the plugin between real-time and offline processing, re-running the plugin's
    /// `setupProcessing` so it can adjust quality / look-ahead for a faster-than-real-time
    /// bounce.
    ///
    /// Like [`Self::reconfigure`], the plugin must **not** be processing: call
    /// [`Self::stop_processing`] first. Returns an error if called while processing. Works both
    /// in-process and across process isolation.
    pub fn set_process_mode(&mut self, mode: ProcessMode) -> Result<()> {
        if self.is_processing {
            return Err(Error::Other(
                "cannot set process mode while processing; call stop_processing() first"
                    .to_string(),
            ));
        }
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .set_process_mode(mode)
    }

    /// Query the current speaker arrangement of each audio input/output bus. Works both
    /// in-process and across process isolation.
    pub fn bus_arrangements(&self) -> Result<crate::audio::BusArrangements> {
        self.internal
            .as_ref()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .bus_arrangements()
    }

    /// Request specific speaker arrangements for the audio buses (e.g. force stereo, or a
    /// surround layout). The slices give one [`SpeakerArrangement`](crate::audio::SpeakerArrangement)
    /// per input bus and per output bus, in bus-index order.
    ///
    /// Re-runs the plugin's `setupProcessing`, so the plugin must **not** be processing (call
    /// [`Self::stop_processing`] first). A plugin may decline a requested layout and keep its
    /// own; re-query with [`Self::bus_arrangements`] to see what was actually applied. Errors
    /// while processing. Works both in-process and across process isolation.
    pub fn set_bus_arrangements(
        &mut self,
        inputs: &[crate::audio::SpeakerArrangement],
        outputs: &[crate::audio::SpeakerArrangement],
    ) -> Result<()> {
        if self.is_processing {
            return Err(Error::Other(
                "cannot set bus arrangements while processing; call stop_processing() first"
                    .to_string(),
            ));
        }
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .set_bus_arrangements(inputs, outputs)?;
        self.sync_live_info();
        Ok(())
    }

    /// Activate or deactivate a single bus on the plugin (`IComponent::activateBus`).
    ///
    /// Hosts must explicitly activate the buses they intend to use; a plugin's secondary
    /// buses (sidechain / aux inputs, extra outputs) commonly start **inactive** and only
    /// receive/produce audio once activated. (The load sequence already activates the main
    /// audio and event buses, so call this to enable the rest.)
    ///
    /// `media_type` selects audio vs event buses and `direction` selects input vs output;
    /// `bus_index` is the 0-based index within that `(media_type, direction)` group (the
    /// same indexing as [`crate::discovery::BusLayout`]). `active` true activates, false
    /// deactivates.
    ///
    /// VST3 requires bus activation to happen while the component is **inactive** — i.e.
    /// before processing starts. This therefore returns an error if called while the plugin
    /// is processing; call [`Self::stop_processing`] first, activate the bus, then
    /// [`Self::start_processing`] again. Returns an error for an out-of-range `bus_index`,
    /// and under process isolation activation marshals across the boundary.
    pub fn set_bus_active(
        &mut self,
        media_type: crate::audio::MediaType,
        direction: crate::audio::BusDirection,
        bus_index: i32,
        active: bool,
    ) -> Result<()> {
        if self.is_processing {
            return Err(Error::Other(
                "cannot activate a bus while processing; call stop_processing() first".to_string(),
            ));
        }
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .set_bus_active(media_type, direction, bus_index, active)?;
        self.sync_live_info();
        Ok(())
    }

    /// Get all parameters
    pub fn get_parameters(&self) -> Result<Vec<Parameter>> {
        self.internal
            .as_ref()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .get_all_parameters()
    }

    /// Set a parameter value by ID
    pub fn set_parameter(&mut self, id: u32, value: f64) -> Result<()> {
        if !(0.0..=1.0).contains(&value) {
            return Err(Error::InvalidParameter(format!(
                "Value {} is out of range [0.0, 1.0]",
                value
            )));
        }

        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .set_parameter(id, value)?;

        // Trigger callback if set
        if let Some(ref callback) = self.parameter_change_callback {
            callback(id, value);
        }

        Ok(())
    }

    /// Return all cached controller assignments, including one-to-many mappings.
    /// Mapping 2 is preferred; legacy mappings are available for input only.
    /// Call `service_host_requests` on the control thread to refresh changed mappings.
    pub fn midi_controller_assignments(
        &self,
        direction: crate::audio::BusDirection,
    ) -> Result<Vec<crate::midi::MidiControllerAssignment>> {
        self.internal
            .as_ref()
            .ok_or_else(|| Error::Other("Plugin not initialized".into()))?
            .midi_controller_assignments(direction)
    }

    /// Send a normalized controller value to every mapped parameter, without triggering learn.
    /// Unmapped controllers are ignored. MIDI 2 UMP byte parsing is not performed here.
    pub fn send_midi_controller_at(
        &mut self,
        bus: i32,
        channel: MidiChannel,
        controller: crate::midi::MidiController,
        value: f64,
        sample_offset: i32,
    ) -> Result<()> {
        if bus < 0 || !controller.is_valid() || !(0.0..=1.0).contains(&value) {
            return Err(Error::InvalidParameter(
                "invalid controller address or normalized value".into(),
            ));
        }
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".into()))?
            .send_midi_controller_at(bus, channel, controller, value, sample_offset.max(0))
    }

    /// Notify MIDI learn on the plugin's control thread. Returns false if unsupported or
    /// declined. Learning changes are applied by the next `service_host_requests` call.
    pub fn notify_live_midi_controller(
        &mut self,
        bus: i32,
        channel: MidiChannel,
        controller: crate::midi::MidiController,
    ) -> Result<bool> {
        if bus < 0 || !controller.is_valid() {
            return Err(Error::InvalidParameter("invalid controller address".into()));
        }
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".into()))?
            .notify_live_midi_controller(bus, channel, controller)
    }

    /// Deliver a live MIDI event and queue any controller-learn notification.
    /// Call `service_host_requests` on the control thread each UI tick to service learning.
    /// Sequenced events should use `send_midi_event_at` instead.
    pub fn send_live_midi_event(&mut self, event: MidiEvent) -> Result<()> {
        validate_midi_event(&event)?;
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".into()))?
            .send_live_midi_event(event)
    }

    /// Query keyswitch/articulation metadata on the control thread. Returns an empty list
    /// when the plugin does not support IKeyswitchController.
    pub fn keyswitches(
        &self,
        bus: i32,
        channel: MidiChannel,
    ) -> Result<Vec<crate::midi::KeyswitchInfo>> {
        if bus < 0 {
            return Err(Error::InvalidParameter(
                "event bus must be nonnegative".into(),
            ));
        }
        self.internal
            .as_ref()
            .ok_or_else(|| Error::Other("Plugin not initialized".into()))?
            .keyswitches(bus, channel)
    }

    /// Seek the next processing block without changing tempo or playing state.
    /// This is allocation-free in-process and available through isolation as well.
    pub fn set_transport_position(&mut self, position: TransportPosition) -> Result<()> {
        if !position.quarter_notes.is_finite() {
            return Err(Error::InvalidParameter(
                "transport musical position must be finite".into(),
            ));
        }
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".into()))?
            .set_transport_position(position)
    }

    /// Project position at the start of the next processing block.
    pub fn transport_position(&self) -> Result<TransportPosition> {
        self.internal
            .as_ref()
            .ok_or_else(|| Error::Other("Plugin not initialized".into()))?
            .transport_position()
    }

    /// Supply the complete host-owned VST3 `ProcessContext` transport state for the next block.
    ///
    /// Covers bar position, time signature (including `1/32`), cycle/loop bounds,
    /// playing/recording/cycle-active flags, negative preroll positions, and explicit `k*Valid`
    /// flags, while keeping `continousTimeSamples` strictly monotonic across seeks, reverse
    /// jumps, preroll, loop wraps, and split chunks.
    ///
    /// Allocation-free in-process and marshalled (including post-crash recovery replay) across
    /// process isolation.
    pub fn set_transport_state(&mut self, state: TransportState) -> Result<()> {
        state.validate()?;
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".into()))?
            .set_transport_state(state)
    }

    /// Read the host transport state scheduled for the next processing block.
    pub fn transport_state(&self) -> Result<TransportState> {
        self.internal
            .as_ref()
            .ok_or_else(|| Error::Other("Plugin not initialized".into()))?
            .transport_state()
    }

    /// Monotonic `continousTimeSamples` counter advertised in the host `ProcessContext`.
    ///
    /// Advances by processed frames on every block/chunk regardless of playing state, seeks,
    /// reverse/preroll positions, or loop wraps.
    pub fn continuous_time_samples(&self) -> Result<i64> {
        self.internal
            .as_ref()
            .ok_or_else(|| Error::Other("Plugin not initialized".into()))?
            .continuous_time_samples()
    }

    /// Toggle the transport recording state (`kRecording`) in the host `ProcessContext` for the
    /// next block. Works both in-process and across process isolation.
    pub fn set_recording(&mut self, recording: bool) -> Result<()> {
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".into()))?
            .set_recording(recording)
    }

    /// Configure the transport cycle/loop state (`kCycleActive`) and optional loop bounds
    /// (`cycleStartMusic`..`cycleEndMusic`, `kCycleValid`) for the next block.
    pub fn set_cycle(&mut self, active: bool, cycle: Option<TransportCycle>) -> Result<()> {
        if let Some(cycle) = cycle {
            cycle.validate()?;
        }
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".into()))?
            .set_cycle(active, cycle)
    }

    /// Set or clear the host-supplied bar start position (`barPositionMusic`, `kBarPositionValid`)
    /// in quarter notes for the next block.
    pub fn set_bar_position(&mut self, bar_position_music: Option<f64>) -> Result<()> {
        if let Some(bar) = bar_position_music {
            if !bar.is_finite() {
                return Err(Error::InvalidParameter(
                    "transport bar position must be finite".into(),
                ));
            }
        }
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".into()))?
            .set_bar_position(bar_position_music)
    }

    /// Set a parameter value at a specific sample offset within the next process block.
    ///
    /// This is the sample-accurate building block for automation: call it once per
    /// sub-block point (e.g. from [`ParameterAutomation::points_for_block`]) and the plugin
    /// receives the changes at their offsets in the next `process_audio`. Like
    /// [`Self::set_parameter`], `value` is normalized `0.0..=1.0`.
    ///
    /// `sample_offset` is clamped to the block. Under process isolation the offset **is** now
    /// carried across the boundary and applied by the helper's in-process plugin.
    ///
    /// [`ParameterAutomation::points_for_block`]: crate::parameters::ParameterAutomation::points_for_block
    pub fn set_parameter_at(&mut self, id: u32, value: f64, sample_offset: i32) -> Result<()> {
        if !(0.0..=1.0).contains(&value) {
            return Err(Error::InvalidParameter(format!(
                "Value {} is out of range [0.0, 1.0]",
                value
            )));
        }
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .set_parameter_at(id, value, sample_offset)
    }

    /// Queue a bounded batch of sample-accurate parameter changes for the next process block.
    ///
    /// Admission is **all-or-nothing**: every entry is validated before any state is mutated
    /// (`changes.len() <= MAX_PARAMETER_BATCH_SIZE`, every `value` finite and in `0.0..=1.0`,
    /// every `sample_offset >= 0`), and if the plugin's bounded pending queue does not have room
    /// for the entire batch an error is returned without partially applying any change.
    ///
    /// Reuses the existing parameter queue and prepared processing path (no second automation
    /// pipeline) and marshals in a single IPC roundtrip under process isolation.
    pub fn set_parameter_batch(&mut self, changes: &[ParameterChange]) -> Result<()> {
        if changes.is_empty() {
            return Ok(());
        }
        if changes.len() > MAX_PARAMETER_BATCH_SIZE {
            return Err(Error::InvalidParameter(format!(
                "parameter batch length {} exceeds maximum {MAX_PARAMETER_BATCH_SIZE}",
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
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .set_parameter_batch(changes)?;

        if let Some(ref callback) = self.parameter_change_callback {
            for change in changes {
                callback(change.id, change.value);
            }
        }

        Ok(())
    }

    /// Audio-thread automation path: queue a processor point without invoking the controller
    /// or user callback. Values are validated on the control thread before commands enter the
    /// playback rings; this defensive check keeps direct internal callers honest.
    pub(crate) fn queue_processor_parameter_at(
        &mut self,
        id: u32,
        value: f64,
        sample_offset: i32,
    ) -> Result<()> {
        if !value.is_finite() || !(0.0..=1.0).contains(&value) {
            return Err(Error::InvalidParameter(format!(
                "Value {} is out of range [0.0, 1.0]",
                value
            )));
        }
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .queue_processor_parameter_at(id, value, sample_offset)
    }

    /// Change the transport tempo (beats per minute) advertised to the plugin in the host
    /// `ProcessContext`, taking effect on the **next** processed block — even while the plugin
    /// is actively processing. Drives tempo-synced DSP (LFOs, synced delays, arpeggiators).
    ///
    /// `bpm` must be finite and greater than `0` (a non-positive tempo would freeze or reverse
    /// the derived musical playhead). Works both in-process and across process isolation.
    pub fn set_tempo(&mut self, bpm: f64) -> Result<()> {
        if !(bpm.is_finite() && bpm > 0.0) {
            return Err(Error::InvalidParameter(format!(
                "tempo must be finite and positive, got {bpm}"
            )));
        }
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .set_tempo(bpm)
    }

    /// Change the transport time signature advertised to the plugin in the host
    /// `ProcessContext` (`numerator`/`denominator`, e.g. `7, 8` or `5, 32`), taking effect on the
    /// **next** processed block — even while the plugin is actively processing.
    ///
    /// `numerator` must be greater than `0` and `denominator` must be a power of two between
    /// `1` and `32` (`1`, `2`, `4`, `8`, `16`, or `32`) — the standard note values a VST3 time
    /// signature can denominate. Works both in-process and across process isolation.
    pub fn set_time_signature(&mut self, numerator: i32, denominator: i32) -> Result<()> {
        let ts = TimeSignature::new(numerator, denominator)?;
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .set_time_signature(ts.numerator, ts.denominator)
    }

    /// Toggle the transport playing state advertised to the plugin in the host
    /// `ProcessContext` (the `kPlaying` flag), taking effect on the **next** processed block —
    /// even while the plugin is actively processing.
    ///
    /// While playing, the host advances the continuous and musical playhead each block; while
    /// stopped, the playhead still advances but the plugin sees the transport as not playing
    /// (so tempo-synced effects can react to a paused transport). Works both in-process and
    /// across process isolation.
    pub fn set_playing(&mut self, playing: bool) -> Result<()> {
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .set_playing(playing)
    }

    /// Enumerate the plugin's units and their program lists (`IUnitInfo`).
    ///
    /// Returns an empty list for plugins that don't implement `IUnitInfo`. The root unit (id
    /// `0`) is typically present. Works both in-process and across process isolation.
    pub fn get_units(&self) -> Result<Vec<PluginUnit>> {
        self.internal
            .as_ref()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .get_units()
    }

    /// Select a program (preset) in a unit's program list (`IUnitInfo`).
    ///
    /// `unit_id` is a [`PluginUnit::id`] from [`get_units`](Self::get_units) (the root unit is
    /// `0`); `program_index` is a 0-based index into that unit's [`PluginUnit::programs`].
    /// Internally this locates the unit's program-change parameter (the controller parameter
    /// tied to the unit with the VST3 `kIsProgramChange` flag) and sets it to the normalized
    /// value `program_index / max(1, program_count - 1)`, driving both the controller (for the
    /// editor/display) and the processor (for the audio DSP).
    ///
    /// Returns an error for an unknown unit, a unit with no program list, an out-of-range
    /// index, a plugin that doesn't implement `IUnitInfo`, or a plugin running under process
    /// isolation only if the helper cannot resolve the unit. Works both in-process and across
    /// the isolation boundary.
    pub fn select_program(&mut self, unit_id: i32, program_index: i32) -> Result<()> {
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .select_program(unit_id, program_index)
    }

    /// Return the unit currently selected by the plugin, or `None` without `IUnitInfo`.
    pub fn selected_unit(&self) -> Result<Option<i32>> {
        self.internal
            .as_ref()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .selected_unit()
    }

    /// Select a unit through `IUnitInfo::selectUnit`.
    pub fn select_unit(&mut self, unit_id: i32) -> Result<()> {
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .select_unit(unit_id)
    }

    /// Query the plugin's MIDI-pitch names for one program.
    pub fn program_pitch_names(
        &self,
        program_list_id: i32,
        program_index: i32,
    ) -> Result<Vec<ProgramPitchName>> {
        self.internal
            .as_ref()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .program_pitch_names(program_list_id, program_index)
    }

    /// Read opaque per-program data, or `None` when `IProgramListData` is absent/unsupported.
    pub fn get_program_data(
        &self,
        program_list_id: i32,
        program_index: i32,
    ) -> Result<Option<Vec<u8>>> {
        self.internal
            .as_ref()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .get_program_data(program_list_id, program_index)
    }

    /// Restore opaque per-program data through `IProgramListData`.
    pub fn set_program_data(
        &mut self,
        program_list_id: i32,
        program_index: i32,
        data: &[u8],
    ) -> Result<()> {
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .set_program_data(program_list_id, program_index, data)
    }

    /// Read opaque per-unit data, or `None` when `IUnitData` is absent/unsupported.
    pub fn get_unit_data(&self, unit_id: i32) -> Result<Option<Vec<u8>>> {
        self.internal
            .as_ref()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .get_unit_data(unit_id)
    }

    /// Restore opaque per-unit data through `IUnitData`.
    pub fn set_unit_data(&mut self, unit_id: i32, data: &[u8]) -> Result<()> {
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .set_unit_data(unit_id, data)
    }

    /// Begin a controller-side host edit session for a parameter.
    pub fn begin_host_edit(&mut self, parameter_id: u32) -> Result<()> {
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .begin_host_edit(parameter_id)
    }

    /// End a controller-side host edit session previously begun with [`Self::begin_host_edit`].
    pub fn end_host_edit(&mut self, parameter_id: u32) -> Result<()> {
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .end_host_edit(parameter_id)
    }

    /// Notify a controller implementing `IMidiLearn` of live MIDI-controller input.
    pub fn send_midi_learn(&mut self, bus: i32, channel: i16, controller: u16) -> Result<()> {
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .send_midi_learn(bus, channel, controller)
    }

    /// Report the host's automation mode to a controller implementing `IAutomationState`.
    pub fn set_automation_state(&mut self, state: AutomationState) -> Result<()> {
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .set_automation_state(state)
    }

    /// Map a parameter id from an older/replaced plugin class through `IRemapParamID`.
    ///
    /// `old_plugin_uid` must be the canonical separator-free 32-hex-character VST3 class id.
    /// Returns `None` when the controller does not implement remapping or has no mapping for
    /// this class/id pair. On Windows the canonical id is converted to COM-compatible byte
    /// order before the controller is called. Works both in-process and across isolation.
    pub fn remap_parameter_id(
        &self,
        old_plugin_uid: &str,
        old_param_id: u32,
    ) -> Result<Option<u32>> {
        if crate::internal::utils::parse_class_uid(old_plugin_uid).is_none() {
            return Err(Error::InvalidParameter(
                "plugin UID must contain exactly 32 hexadecimal characters".to_string(),
            ));
        }
        self.internal
            .as_ref()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .remap_parameter_id(old_plugin_uid, old_param_id)
    }

    /// The plugin's reported processing latency in samples (e.g. from look-ahead or
    /// oversampling), via `IAudioProcessor::getLatencySamples`. Use it to delay-compensate
    /// when aligning the plugin's output with other signals. `0` if it reports none. Works
    /// both in-process and across process isolation.
    pub fn latency_samples(&self) -> u32 {
        self.internal
            .as_ref()
            .map(|i| i.latency_samples())
            .unwrap_or(0)
    }

    /// The plugin's reported tail length in samples (how long it keeps producing output
    /// after input stops — e.g. reverb/delay), via `IAudioProcessor::getTailSamples`. `0`
    /// means no tail; `u32::MAX` means an infinite tail. Works both in-process and across
    /// process isolation.
    pub fn tail_samples(&self) -> u32 {
        self.internal
            .as_ref()
            .map(|i| i.tail_samples())
            .unwrap_or(0)
    }

    /// Resolve a MIDI controller to the parameter it's mapped to, via the plugin's
    /// `IMidiMapping` (`getMidiControllerAssignment`).
    ///
    /// `bus` is the event input bus index (usually `0`), `channel` the 0-based MIDI channel,
    /// and `cc` the MIDI controller number (`0–127`, or the VST3 specials such as `128`
    /// aftertouch / `129` pitch-bend). Returns the parameter id the controller drives, or
    /// `None` if the plugin doesn't implement `IMidiMapping` or the controller is unmapped.
    /// Works both in-process and across process isolation.
    pub fn midi_cc_to_parameter(&self, bus: i32, channel: i16, cc: u16) -> Option<u32> {
        // VST3 controller numbers are 0..130 (0–127 MIDI CCs + the specials up to pitch-bend).
        // Reject out-of-range values rather than forwarding a meaningless controller number.
        if cc > 129 {
            return None;
        }
        self.internal
            .as_ref()?
            .midi_cc_to_parameter(bus, channel, cc)
    }

    /// Resolve a unit to the parameter that selects its program, and how many programs its list
    /// holds, from the table `IUnitInfo` filled at load and after a restart.
    ///
    /// Program `n` of a count-`c` list is the parameter at `n / (c - 1)`, `0` for a one-program
    /// list; that is the point a `MidiEvent::ProgramChange` queues, on unit `0`, and that
    /// [`select_program`](Self::select_program) sets. Returns `None` for a unit with no
    /// program list, a plugin without `IUnitInfo`, or a plugin under process isolation. It reads
    /// the table and neither allocates nor calls the plugin, so the audio thread may use it to
    /// queue a program change through [`set_parameter_at`](Self::set_parameter_at).
    pub fn program_change_parameter(&self, unit_id: i32) -> Option<(u32, i32)> {
        self.internal.as_ref()?.program_change_parameter(unit_id)
    }

    /// Get a parameter value by ID
    pub fn get_parameter(&self, id: u32) -> Result<f64> {
        self.internal
            .as_ref()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .get_parameter(id)
    }

    /// Format a parameter value as the plugin itself would display it.
    ///
    /// VST3 keeps all parameter values normalized (0.0–1.0) and delegates
    /// human-readable formatting to the plugin's controller. This asks the plugin to
    /// render `normalized` for parameter `id`, returning exactly what its own UI would
    /// show — e.g. `"440.00 Hz"`, `"-6.0 dB"`, `"Sine"`. Prefer this over
    /// [`Parameter::format_value`], which can only approximate without the plugin's
    /// internal mapping.
    pub fn format_parameter(&self, id: u32, normalized: f64) -> Result<String> {
        if !normalized.is_finite() || !(0.0..=1.0).contains(&normalized) {
            return Err(Error::InvalidParameter(format!(
                "Value {normalized} is out of range [0.0, 1.0]"
            )));
        }
        self.internal
            .as_ref()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .format_parameter(id, normalized)
    }

    /// Parse a human-readable display string into a normalized parameter value (`0.0..=1.0`)
    /// using the plugin's `IEditController::getParamValueByString`.
    ///
    /// Rejects strings containing NUL characters, plugin parse failures, and non-finite or
    /// out-of-range values returned by a plugin.
    pub fn parse_parameter(&self, id: u32, text: &str) -> Result<f64> {
        self.internal
            .as_ref()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .parse_parameter(id, text)
    }

    /// Set a parameter by name
    pub fn set_parameter_by_name(&mut self, name: &str, value: f64) -> Result<()> {
        let params = self.get_parameters()?;
        let param = params
            .iter()
            .find(|p| p.name == name)
            .ok_or_else(|| Error::InvalidParameter(format!("Parameter '{}' not found", name)))?;

        self.set_parameter(param.id, value)
    }

    /// Find a parameter by name
    pub fn find_parameter(&self, name: &str) -> Result<Parameter> {
        let params = self.get_parameters()?;
        params
            .into_iter()
            .find(|p| p.name == name)
            .ok_or_else(|| Error::InvalidParameter(format!("Parameter '{}' not found", name)))
    }

    /// Send a MIDI note on event
    pub fn send_midi_note(&mut self, note: u8, velocity: u8, channel: MidiChannel) -> Result<()> {
        validate_note(note)?;
        validate_velocity(velocity)?;

        let event = MidiEvent::NoteOn {
            channel,
            note,
            velocity,
        };
        self.send_midi_event(event)
    }

    /// Send a key-based VST3 note-on carrying an explicit microtonal tuning offset in cents
    /// (`NoteOnEvent::tuning`, where `1.0` = +1 cent, `-1.0` = -1 cent).
    ///
    /// Retains ordinary key-based (`noteId = -1`) release semantics: pair with
    /// [`send_midi_note_off`](Self::send_midi_note_off) (or [`MidiEvent::NoteOff`]), and
    /// overlapping tuned notes on the same key are each accounted for until released or cleared by
    /// [`midi_panic`](Self::midi_panic). For per-voice note IDs with independent releases, use
    /// [`note_on_tuned`](Self::note_on_tuned).
    ///
    /// Works both in-process and across process isolation.
    pub fn send_midi_note_tuned(
        &mut self,
        note: u8,
        velocity: u8,
        channel: MidiChannel,
        tuning_cents: f32,
    ) -> Result<()> {
        self.send_midi_note_tuned_at(note, velocity, channel, tuning_cents, 0)
    }

    /// [`send_midi_note_tuned`](Self::send_midi_note_tuned) scheduled at a sample offset within
    /// the next block.
    pub fn send_midi_note_tuned_at(
        &mut self,
        note: u8,
        velocity: u8,
        channel: MidiChannel,
        tuning_cents: f32,
        sample_offset: i32,
    ) -> Result<()> {
        validate_note(note)?;
        validate_velocity(velocity)?;
        let tuning_cents = crate::midi::validate_note_tuning_cents(tuning_cents)?;
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .send_midi_note_tuned_at(note, velocity, channel, tuning_cents, sample_offset)
    }

    /// Send a MIDI note off event
    pub fn send_midi_note_off(&mut self, note: u8, channel: MidiChannel) -> Result<()> {
        validate_note(note)?;

        let event = MidiEvent::NoteOff {
            channel,
            note,
            velocity: 0,
        };
        self.send_midi_event(event)
    }

    /// Send a MIDI control change event
    pub fn send_midi_cc(&mut self, controller: u8, value: u8, channel: MidiChannel) -> Result<()> {
        validate_controller(controller)?;
        validate_cc_value(value)?;

        let event = MidiEvent::ControlChange {
            channel,
            controller,
            value,
        };
        self.send_midi_event(event)
    }

    /// Send a generic MIDI event.
    ///
    /// Every data field is range-checked against the MIDI spec (`0–127`, or `0–16383` for
    /// pitch bend) before the event reaches the plugin, the same way
    /// [`send_midi_note`](Self::send_midi_note) and [`send_midi_cc`](Self::send_midi_cc)
    /// check theirs.
    pub fn send_midi_event(&mut self, event: MidiEvent) -> Result<()> {
        validate_midi_event(&event)?;
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .send_midi_event(event)
    }

    /// Schedule a MIDI event at a sample offset within the **next** [`process_audio`] block.
    ///
    /// Use this for sample-accurate sequencing: an event sent with `sample_offset = N` takes
    /// effect `N` frames into the next processed block, rather than at its start. Keep the
    /// offset within the upcoming block's frame count ([`Plugin::block_size`] is the maximum);
    /// a negative offset is treated as 0, and an offset past the block end is plugin-defined.
    ///
    /// Works both in-process and across process isolation — the offset is carried across the
    /// boundary and applied by the helper's in-process plugin. The event's data fields are
    /// range-checked exactly as in [`send_midi_event`](Self::send_midi_event).
    ///
    /// [`process_audio`]: Self::process_audio
    pub fn send_midi_event_at(&mut self, event: MidiEvent, sample_offset: i32) -> Result<()> {
        validate_midi_event(&event)?;
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .send_midi_event_at(event, sample_offset)
    }

    /// Send a fully owned VST3 event.
    ///
    /// This is the lossless event path for SysEx, note-expression text/integer values, chord,
    /// and scale events. Pointer-backed data is owned by `event` and kept alive until the plugin
    /// has consumed it.
    pub fn send_plugin_event(&mut self, event: PluginEvent) -> Result<()> {
        validate_plugin_event(&event)?;
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .send_plugin_event(event)
    }

    /// Send MIDI SysEx bytes at block start.
    pub fn send_sysex(&mut self, bytes: Vec<u8>) -> Result<()> {
        self.send_plugin_event(PluginEvent::sysex(bytes))
    }

    /// Send MIDI SysEx bytes at a sample offset within the next process block.
    pub fn send_sysex_at(&mut self, bytes: Vec<u8>, sample_offset: i32) -> Result<()> {
        self.send_plugin_event(PluginEvent::sysex(bytes).at(sample_offset))
    }

    /// Reserve `messages` SysEx buffers of `bytes` capacity each for
    /// [`send_sysex_from_slice_at`](Self::send_sysex_from_slice_at), adding to any reserved
    /// before. It allocates, so call it before the audio thread runs, for instance right after
    /// loading. Each call adds one size, so a host can reserve a few large buffers beside many
    /// small ones.
    pub fn reserve_sysex(&mut self, messages: usize, bytes: usize) -> Result<()> {
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .reserve_sysex(messages, bytes)
    }

    /// Preallocate the queues the host populates in `inputParameterChanges`, `queues` of them
    /// with `points` points each, and stop them growing.
    ///
    /// Same-offset writes coalesce in place without consuming extra slots. Distinct offsets past
    /// `points` on one parameter, or distinct parameters past `queues` in one block, are refused
    /// without allocating and counted in [`input_parameter_refusals`](Self::input_parameter_refusals).
    /// Call before the audio thread runs; a later call replaces the pool. An isolated plugin
    /// reserves nothing.
    pub fn reserve_input_parameters(&mut self, queues: usize, points: usize) -> Result<()> {
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .reserve_input_parameters(queues, points)
    }

    /// How many input parameter writes the bounded pool created by
    /// [`reserve_input_parameters`](Self::reserve_input_parameters) has refused since load.
    pub fn input_parameter_refusals(&self) -> u64 {
        self.internal
            .as_ref()
            .map_or(0, |internal| internal.input_parameter_refusals())
    }

    /// How many pending host parameter changes were dropped because the bounded pending queue
    /// was full before a block drained it.
    pub fn dropped_parameter_changes(&self) -> u64 {
        self.internal
            .as_ref()
            .map_or(0, |internal| internal.dropped_parameter_changes())
    }

    /// Preallocate the queues the processor writes `outputParameterChanges` into, `queues` of
    /// them with `points` points each, and stop them growing.
    ///
    /// Without it the pool grows inside `process` the first time a plugin names more output
    /// parameters in one block than any block before, or writes more points to one, which
    /// allocates on the audio thread. After it, a parameter past `queues` in one block, or a
    /// point past `points` on one parameter, is refused (`addParameterData` returns null,
    /// `addPoint` `kResultFalse`) and counted in
    /// [`output_parameter_refusals`](Self::output_parameter_refusals). It allocates, so call it
    /// before the audio thread runs, for instance right after loading; a later call replaces
    /// the pool. An isolated plugin reserves nothing.
    pub fn reserve_output_parameters(&mut self, queues: usize, points: usize) -> Result<()> {
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .reserve_output_parameters(queues, points)
    }

    /// How many output parameter writes the pool
    /// [`reserve_output_parameters`](Self::reserve_output_parameters) made has refused since
    /// the plugin loaded: one per parameter refused a queue, and one per point refused. It
    /// reads an atomic, so the audio thread may call it after a block.
    pub fn output_parameter_refusals(&self) -> u64 {
        self.internal
            .as_ref()
            .map_or(0, |internal| internal.output_parameter_refusals())
    }

    /// Have `process` take the editor's gesture log as it hears the values, into a buffer of
    /// `capacity` gestures reserved here, for the audio thread to read after each block with
    /// [`drain_heard_parameter_edits`](Self::drain_heard_parameter_edits).
    ///
    /// Without it a host reads the gestures with [`take_parameter_edits`](Self::take_parameter_edits),
    /// on its own thread and with no block to place them in. After it, each block moves the log
    /// into the buffer in the chunk whose processor took the values, so a gesture is placed at
    /// the block, and the frame of the block, the plugin heard it in; a gesture is never placed
    /// before then, and is placed a block late only when `performEdit` was between its two
    /// pushes as the block started. `take_parameter_edits` then finds only what no block has
    /// taken yet. A gesture past `capacity` in one block, or past the log's own cap of 4096
    /// between two blocks, is dropped and counted in
    /// [`parameter_edit_refusals`](Self::parameter_edit_refusals). It allocates, so call it
    /// before the audio thread runs; a later call replaces the buffer and its gestures, and a
    /// `capacity` of 0 stops the capture. An isolated plugin captures nothing.
    pub fn capture_parameter_edits(&mut self, capacity: usize) -> Result<()> {
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .capture_parameter_edits(capacity)
    }

    /// Hand `each` the gestures the last block's `process` heard, oldest first, with the frame
    /// of that block each one's value reached the processor at, and empty the buffer. Returns
    /// how many. For the audio thread, after `process_audio`: it takes no lock and allocates and
    /// frees nothing. None unless [`capture_parameter_edits`](Self::capture_parameter_edits) was
    /// called.
    pub fn drain_heard_parameter_edits(
        &mut self,
        mut each: impl FnMut(i32, &ParameterEdit),
    ) -> usize {
        self.internal.as_mut().map_or(0, |internal| {
            internal.drain_heard_parameter_edits(&mut each)
        })
    }

    /// How many of the editor's gestures were lost since the plugin loaded: refused because
    /// the log held 4096 that nothing had taken, or past the buffer
    /// [`capture_parameter_edits`](Self::capture_parameter_edits) reserved in one block. It
    /// reads an atomic, so the audio thread may call it after a block.
    pub fn parameter_edit_refusals(&self) -> u64 {
        self.internal
            .as_ref()
            .map_or(0, |internal| internal.parameter_edit_refusals())
    }

    /// The control thread's link to this plugin, for a host whose audio thread holds the
    /// `Plugin` (behind a lock it only `try_lock`s, say): see [`ControlLink`]. Call it on the
    /// thread that loaded the plugin. `None` for an isolated plugin.
    pub fn control_link(&self) -> Option<ControlLink> {
        self.internal
            .as_ref()
            .and_then(|internal| internal.control_link())
    }

    /// Queue a copy of the SysEx message `bytes` at a sample offset within the next process
    /// block, for the audio thread.
    ///
    /// In process it copies into the smallest free buffer [`reserve_sysex`](Self::reserve_sysex)
    /// reserved, and `process_audio` hands the buffer back to the reserve when the block is done,
    /// so neither call allocates or frees for it. Returns `false`, queuing nothing, when no
    /// reserved buffer that fits is free, the event list is full, the offset is negative or
    /// the message is longer than [`MAX_EVENT_PAYLOAD_BYTES`]. An isolated plugin sends an
    /// owned copy, which allocates.
    pub fn send_sysex_from_slice_at(&mut self, bytes: &[u8], sample_offset: i32) -> bool {
        if sample_offset < 0 || bytes.len() > MAX_EVENT_PAYLOAD_BYTES {
            return false;
        }
        self.internal
            .as_mut()
            .is_some_and(|internal| internal.send_sysex_from_slice_at(bytes, sample_offset))
    }

    /// Start a note and get a per-voice [`NoteId`](crate::midi::NoteId) handle for sending
    /// per-note (MPE-style) expression to that exact voice via
    /// [`send_note_expression`](Self::send_note_expression).
    ///
    /// Unlike [`send_midi_note`](Self::send_midi_note) (which uses a shared note id and can't be
    /// individually expressed), this allocates a unique voice id. Pair it with
    /// [`note_off`](Self::note_off). Per-note expression works both in-process and under
    /// process isolation — the calls marshal across the boundary.
    ///
    /// `note` and `velocity` are range-checked (`0–127`), as in
    /// [`send_midi_note`](Self::send_midi_note).
    pub fn note_on(
        &mut self,
        channel: MidiChannel,
        note: u8,
        velocity: u8,
    ) -> Result<crate::midi::NoteId> {
        self.note_on_at(channel, note, velocity, 0)
    }

    /// [`note_on`](Self::note_on) scheduled at a sample offset within the next block.
    ///
    /// `note` and `velocity` must be `0–127`, as for
    /// [`send_midi_note`](Self::send_midi_note).
    pub fn note_on_at(
        &mut self,
        channel: MidiChannel,
        note: u8,
        velocity: u8,
        sample_offset: i32,
    ) -> Result<crate::midi::NoteId> {
        self.note_on_tuned_at(channel, note, velocity, 0.0, sample_offset)
    }

    /// Start a per-voice note with an explicit VST3 `NoteOnEvent::tuning` offset in cents and
    /// return its unique [`NoteId`](crate::midi::NoteId).
    ///
    /// Overlapping tuned notes on the same MIDI key receive distinct `NoteId`s and retain exact
    /// release obligations (carrying channel, pitch, note id, and tuning on `NoteOffEvent`) for
    /// both [`note_off`](Self::note_off) and [`midi_panic`](Self::midi_panic). Works both
    /// in-process and across process isolation.
    pub fn note_on_tuned(
        &mut self,
        channel: MidiChannel,
        note: u8,
        velocity: u8,
        tuning_cents: f32,
    ) -> Result<crate::midi::NoteId> {
        self.note_on_tuned_at(channel, note, velocity, tuning_cents, 0)
    }

    /// [`note_on_tuned`](Self::note_on_tuned) scheduled at a sample offset within the next block.
    pub fn note_on_tuned_at(
        &mut self,
        channel: MidiChannel,
        note: u8,
        velocity: u8,
        tuning_cents: f32,
        sample_offset: i32,
    ) -> Result<crate::midi::NoteId> {
        validate_note(note)?;
        validate_velocity(velocity)?;
        let tuning_cents = crate::midi::validate_note_tuning_cents(tuning_cents)?;
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .note_on_tuned(channel, note, velocity, tuning_cents, sample_offset)
    }

    /// Release a note started with [`note_on`](Self::note_on).
    pub fn note_off(&mut self, id: crate::midi::NoteId) -> Result<()> {
        self.note_off_at(id, 0)
    }

    /// [`note_off`](Self::note_off) scheduled at a sample offset within the next block.
    pub fn note_off_at(&mut self, id: crate::midi::NoteId, sample_offset: i32) -> Result<()> {
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .note_off(id, sample_offset)
    }

    /// Send a per-note expression value for a voice (normalized `0.0..=1.0`; bipolar dimensions
    /// like [`Tuning`](crate::midi::NoteExpressionType::Tuning) center at `0.5`). The plugin
    /// must implement `INoteExpressionController` and the dimension must be one it advertises
    /// (see [`note_expressions`](Self::note_expressions)).
    pub fn send_note_expression(
        &mut self,
        id: crate::midi::NoteId,
        kind: crate::midi::NoteExpressionType,
        value: f64,
    ) -> Result<()> {
        self.send_note_expression_at(id, kind, value, 0)
    }

    /// [`send_note_expression`](Self::send_note_expression) scheduled at a sample offset.
    pub fn send_note_expression_at(
        &mut self,
        id: crate::midi::NoteId,
        kind: crate::midi::NoteExpressionType,
        value: f64,
        sample_offset: i32,
    ) -> Result<()> {
        if !(0.0..=1.0).contains(&value) {
            return Err(Error::InvalidParameter(format!(
                "note-expression value {value} out of range [0.0, 1.0]"
            )));
        }
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .send_note_expression(id, kind, value, sample_offset)
    }

    /// Enumerate the per-note expression dimensions the plugin advertises for the given event
    /// bus / channel (defaults: bus 0, channel 0), via `INoteExpressionController`. Empty if the
    /// plugin doesn't implement it.
    pub fn note_expressions(&self) -> Result<Vec<crate::midi::NoteExpressionInfo>> {
        self.internal
            .as_ref()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .note_expressions(0, 0)
    }

    /// Start audio processing
    pub fn start_processing(&mut self) -> Result<()> {
        if self.is_processing {
            return Ok(());
        }

        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .start_processing()?;

        self.is_processing = true;
        Ok(())
    }

    /// Stop audio processing
    pub fn stop_processing(&mut self) -> Result<()> {
        if !self.is_processing {
            return Ok(());
        }

        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .stop_processing()?;

        self.is_processing = false;
        Ok(())
    }

    /// Reset DSP processing (`setProcessing(0)` followed by `setProcessing(1)` when running) and
    /// clear all tracked note-release obligations and queued input events, **without** calling
    /// control-thread-only `IComponent::setActive`.
    ///
    /// Safe to invoke on the audio thread as a hard voice/tail reset when a panic or transport
    /// cut needs to clear internal DSP state cleanly. Works both in-process and across process
    /// isolation.
    pub fn reset_processing(&mut self) -> Result<()> {
        let result = self
            .internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .reset_processing();
        if result.is_err() && self.is_processing {
            self.is_processing = false;
        }
        result
    }

    /// Number of deferred note-off obligations currently waiting to flush into the plugin's
    /// bounded input event list. Zero in steady state; nonzero only while a saturated input
    /// event queue is draining deferred releases across blocks.
    pub fn pending_note_releases(&self) -> usize {
        self.internal
            .as_ref()
            .map_or(0, |internal| internal.pending_note_releases())
    }

    /// Process audio buffers.
    ///
    /// # Thread safety
    ///
    /// Both playback paths call this from the **audio thread**, so any callback registered
    /// with [`Self::on_audio_process`] runs there too — see that method's warning.
    pub fn process_audio(&mut self, buffers: &mut AudioBuffers) -> Result<()> {
        if !self.is_processing {
            return Err(Error::NotProcessing);
        }

        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .process(buffers)?;

        // Update audio levels
        if let Ok(mut levels) = self.audio_levels.lock() {
            levels.update_from_buffers(&buffers.outputs);

            // Trigger audio callback if set
            if let Some(ref callback) = self.audio_callback {
                callback(&levels);
            }
        }

        Ok(())
    }

    /// Return every audio bus's current channel count and activation state.
    pub fn audio_bus_layout(&self) -> Result<AudioBusLayout> {
        self.internal
            .as_ref()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .audio_bus_layout()
    }

    /// Allocate a bus-aware silent buffer set matching the plug-in's current configuration.
    ///
    /// Do this on the control thread when configuring an audio stream, then reuse the returned
    /// storage for every callback. If bus activation or arrangements change, query/create again.
    pub fn create_bus_audio_buffers(&self, block_size: usize) -> Result<BusAudioBuffers> {
        if block_size == 0 {
            return Err(Error::Other(
                "bus audio block size must be greater than zero".to_string(),
            ));
        }
        Ok(BusAudioBuffers::new(
            &self.audio_bus_layout()?,
            block_size,
            self.sample_rate,
        ))
    }

    /// Process audio without flattening VST3 bus boundaries.
    ///
    /// The buffer set must contain every bus in index order, including inactive buses. Its
    /// activation flags and channel counts are validated against the current component state.
    /// Reuse a set created by [`Self::create_bus_audio_buffers`] for allocation-free in-process
    /// steady-state processing.
    pub fn process_bus_audio(&mut self, buffers: &mut BusAudioBuffers) -> Result<()> {
        if !self.is_processing {
            return Err(Error::NotProcessing);
        }
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .process_buses(buffers)?;
        if let Ok(mut levels) = self.audio_levels.lock() {
            levels.update_from_bus_buffers(&buffers.outputs);
            if let Some(ref callback) = self.audio_callback {
                callback(&levels);
            }
        }
        Ok(())
    }

    /// Process borrowed bus-aware planar audio slices through the prepared processing engine.
    ///
    /// Unlike [`Self::process_bus_audio`], callers borrow their own planar channel slices
    /// (`&[f32]` inputs, `&mut [f32]` outputs) without allocating owned `Vec<Vec<f32>>` wrappers.
    /// Active `f32` outputs are wired directly to the caller's `&mut [f32]` slices with zero
    /// output copy, while inputs are copied into internal storage so immutable `&[f32]` slices
    /// remain protected even against misbehaving plugins and `f64`-only processors convert
    /// transparently. Inactive buses always point to independent internal scratch buffers, and
    /// `num_samples == 0` performs a VST3 zero-frame event/parameter flush.
    pub fn process_planar(&mut self, buffers: &mut PlanarAudioBuffers<'_, '_, '_>) -> Result<()> {
        if !self.is_processing {
            return Err(Error::NotProcessing);
        }
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .process_planar(buffers)?;
        if let Ok(mut levels) = self.audio_levels.lock() {
            levels.update_from_planar_outputs(buffers.outputs, buffers.num_samples);
            if let Some(ref callback) = self.audio_callback {
                callback(&levels);
            }
        }
        Ok(())
    }

    /// Process borrowed planar audio slices in place through the prepared processing engine.
    ///
    /// Each bus `i` in `buffers.buses` serves as both input bus `i` and output bus `i`; any
    /// additional read-only input buses (such as sidechains) are supplied in
    /// `buffers.aux_inputs`. True zero-copy in-place processing is used in-process ONLY when
    /// compatible bus shapes, `f32` sample precision, and Rust's exclusive `&mut [f32]`
    /// aliasing contracts are all satisfied — inactive buses still use independent scratch
    /// buffers, `f64`-only processors fall back safely through internal `f64` buffers, and
    /// mismatched bus shapes return an error instead of risking UB.
    pub fn process_planar_in_place(
        &mut self,
        buffers: &mut PlanarInPlaceBuffers<'_, '_, '_>,
    ) -> Result<()> {
        if !self.is_processing {
            return Err(Error::NotProcessing);
        }
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .process_planar_in_place(buffers)?;
        if let Ok(mut levels) = self.audio_levels.lock() {
            levels.update_from_planar_in_place(buffers.buses, buffers.num_samples);
            if let Some(ref callback) = self.audio_callback {
                callback(&levels);
            }
        }
        Ok(())
    }

    /// Get current output levels.
    ///
    /// Recovers automatically if the audio thread panicked while holding the lock
    /// (poisoned mutex) rather than propagating the panic to the caller — metering
    /// must never take down a UI thread polling it.
    pub fn get_output_levels(&self) -> AudioLevels {
        self.audio_levels
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Check if the plugin is currently processing
    pub fn is_processing(&self) -> bool {
        self.is_processing
    }

    /// Set a callback invoked whenever [`Self::set_parameter`] succeeds, with the parameter id
    /// and its new normalized value.
    ///
    /// # This callback runs on the caller's thread — including the audio thread
    ///
    /// It fires inline from `set_parameter`, so it runs on whichever thread made that call.
    /// Playback-ring automation uses a processor-only queue and does not invoke this callback
    /// (or `IEditController`) on the audio thread.
    pub fn on_parameter_change<F>(&mut self, callback: F)
    where
        F: Fn(u32, f64) + Send + 'static,
    {
        self.parameter_change_callback = Some(Box::new(callback));
    }

    /// Set a callback invoked after each [`Self::process_audio`] cycle with the freshly
    /// computed output levels.
    ///
    /// # This callback runs on the AUDIO thread
    ///
    /// It fires from inside `process_audio`, which both playback paths call on the audio
    /// callback thread, while the level mutex is held. Keep the body real-time safe — no
    /// allocation, no locks, no I/O, no blocking on a UI thread. For metering in a UI, poll
    /// [`Self::get_output_levels`] from the UI thread instead.
    pub fn on_audio_process<F>(&mut self, callback: F)
    where
        F: Fn(&AudioLevels) + Send + 'static,
    {
        self.audio_callback = Some(Box::new(callback));
    }

    /// Check if the plugin has a confirmed editor GUI.
    ///
    /// Under the default [`EditorProbePolicy::ProbeOnLoad`], this returns the load-time probe
    /// result (or probes `createView("editor")` if uncached). Under [`EditorProbePolicy::Lazy`],
    /// this **never** calls `createView`: it returns `false` while [`Self::editor_capability`]
    /// is [`EditorCapability::Unprobed`], and `true` only once an editor has been successfully
    /// opened via [`Self::open_editor`].
    pub fn has_editor(&self) -> bool {
        self.internal
            .as_ref()
            .map(|i| i.has_editor())
            .unwrap_or(false)
    }

    /// Open the plugin editor window.
    ///
    /// Under [`EditorProbePolicy::Lazy`], this is the **only** call that invokes
    /// `IEditController::createView`; sizing comes from the attached view via
    /// [`Self::attached_editor_size`] / [`Self::get_editor_size`]. On success, editor
    /// capability transitions to [`EditorCapability::Supported`] and [`PluginInfo::has_gui`]
    /// becomes `true`.
    pub fn open_editor(&mut self, parent: WindowHandle) -> Result<()> {
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .open_editor(parent.0)?;
        self.sync_live_info();
        Ok(())
    }

    /// Drive the Linux `IRunLoop` services (timers and file-descriptor
    /// events) that the plugin's editor registered with the host frame.
    /// VSTGUI-based editors paint and respond ONLY when this runs - call it
    /// on the UI thread every frame (e.g. 30-60 Hz) while an editor is open.
    /// A no-op when nothing is registered, on non-Linux, or under process
    /// isolation.
    pub fn service_run_loop(&mut self) {
        if let Some(internal) = self.internal.as_mut() {
            internal.service_run_loop();
        }
    }

    /// Close the plugin editor window
    pub fn close_editor(&mut self) -> Result<()> {
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .close_editor()
    }

    /// Get the preferred editor size.
    ///
    /// When an editor is open, returns the attached view's size without creating a new view.
    /// When no editor is open:
    /// - Under [`EditorProbePolicy::ProbeOnLoad`] (default), creates and immediately releases a
    ///   temporary view to query its size.
    /// - Under [`EditorProbePolicy::Lazy`], returns an error rather than creating a throwaway
    ///   view; open the editor first and query [`Self::attached_editor_size`].
    pub fn get_editor_size(&self) -> Result<(i32, i32)> {
        self.internal
            .as_ref()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .get_editor_size()
    }

    /// Whether an in-process editor view is currently attached to a host window.
    ///
    /// This only inspects the in-process view and never asks the plugin to create one.
    /// Returns `false` under process isolation; helper-owned windows are not inspected.
    pub fn is_editor_open(&self) -> bool {
        self.internal
            .as_ref()
            .is_some_and(|internal| internal.is_editor_open())
    }

    /// Get the attached editor's current size without creating a temporary view.
    ///
    /// Returns `Ok(None)` when no editor is attached. Unlike [`Self::get_editor_size`], this is
    /// guaranteed not to call `IEditController::createView`.
    /// Returns `Ok(None)` under process isolation; helper-owned windows are not inspected.
    pub fn attached_editor_size(&self) -> Result<Option<(i32, i32)>> {
        self.internal
            .as_ref()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .attached_editor_size()
    }

    /// Whether the attached editor accepts host-driven resize requests.
    ///
    /// Returns `None` when no editor is attached. Unlike [`Self::editor_can_resize`], this is
    /// guaranteed not to call `IEditController::createView`.
    /// Returns `None` under process isolation; helper-owned windows are not inspected.
    pub fn attached_editor_can_resize(&self) -> Option<bool> {
        self.internal
            .as_ref()
            .and_then(|internal| internal.attached_editor_can_resize())
    }

    /// Whether the plugin editor accepts host-driven resize requests.
    ///
    /// With an editor open this reads the live view. With no editor open:
    /// - Under [`EditorProbePolicy::ProbeOnLoad`] (default), creates and releases a throwaway
    ///   view to ask; cache the answer rather than calling it per UI frame.
    /// - Under [`EditorProbePolicy::Lazy`], returns `false` without creating a view; inspect
    ///   [`Self::attached_editor_can_resize`] after opening the editor.
    pub fn editor_can_resize(&self) -> bool {
        self.internal
            .as_ref()
            .is_some_and(|internal| internal.editor_can_resize())
    }

    /// Resize the open plugin editor, honoring the plugin's size constraints.
    ///
    /// Returns the size the plugin accepted, which may differ from the requested dimensions.
    pub fn resize_editor(&mut self, width: i32, height: i32) -> Result<(i32, i32)> {
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .resize_editor(width, height)
    }

    /// Communicate the editor's logical-to-physical content scale.
    ///
    /// Returns `false` when the editor does not implement VST3 content-scale support.
    pub fn set_editor_scale_factor(&mut self, factor: f32) -> Result<bool> {
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .set_editor_scale_factor(factor)
    }

    /// Collect several parameter changes with a [`ParameterUpdate`] and apply them in one call.
    ///
    /// # This batch is not atomic
    ///
    /// The queued changes are applied in the order they were `set`, and the first failure
    /// stops the batch and is returned — the changes queued *before* it have already been
    /// applied to the plugin and are **not** rolled back, and the ones after it were never
    /// attempted. The error does not say how far the batch got. If that matters, call
    /// [`Self::set_parameter`] per parameter and handle each result, or re-read the values
    /// with [`Self::get_parameters`] after an error.
    pub fn update_parameters<F>(&mut self, f: F) -> Result<()>
    where
        F: FnOnce(&mut ParameterUpdate) -> Result<()>,
    {
        let mut update = ParameterUpdate::new(self);
        f(&mut update)?;
        update.apply()
    }

    /// Send MIDI panic (all notes off, all sounds off, reset controllers)
    pub fn midi_panic(&mut self) -> Result<()> {
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .midi_panic()
    }

    /// Drain the parameter values that changed behind the host's back, as
    /// `(parameter_id, normalized_value)` pairs.
    ///
    /// Two sources feed this: edits the plugin's **editor** reported through
    /// `IComponentHandler::performEdit`, and points the **processor** wrote into its
    /// `outputParameterChanges` queue during `process()` (a compressor's gain-reduction readout,
    /// an internal LFO driving a visible control). Call it regularly — every UI frame — to keep
    /// the host's own display in step with the plugin.
    pub fn get_parameter_changes(&self) -> Vec<(u32, f64)> {
        self.internal
            .as_ref()
            .map(|i| i.get_parameter_changes())
            .unwrap_or_default()
    }

    /// Deliver staged processor `outputParameterChanges` feedback and deferred audio-thread
    /// parameter updates to the plugin's own `IEditController::setParamNormalized` on the
    /// control thread, returning how many updates were applied.
    ///
    /// No-op off the control thread. Output feedback delivered to the controller remains visible
    /// to independent host observers via [`Self::drain_output_parameter_changes`] and never
    /// becomes an editor automation gesture.
    pub fn service_controller_feedback(&self) -> usize {
        self.internal
            .as_ref()
            .map_or(0, |i| i.service_controller_feedback())
    }

    /// Drain coalesced processor-originated `outputParameterChanges` feedback for host
    /// observers, independently of controller delivery ([`Self::service_controller_feedback`] /
    /// [`ControlLink::service`]) and explicit editor gestures ([`Self::take_parameter_edits`]).
    pub fn drain_output_parameter_changes(&self) -> Vec<(u32, f64)> {
        self.internal
            .as_ref()
            .map(|i| i.drain_output_parameter_changes())
            .unwrap_or_default()
    }

    /// Drain coalesced latest values for one [`ParameterFeedbackSource`] from the bounded
    /// parameter mirror.
    pub fn drain_parameter_mirror(
        &self,
        source: ParameterFeedbackSource,
    ) -> Vec<ParameterMirrorEntry> {
        self.internal
            .as_ref()
            .map(|i| i.drain_parameter_mirror(source))
            .unwrap_or_default()
    }

    /// Read the latest current-revision mirrored value for parameter `id` across all sources,
    /// preferring the newest write generation.
    pub fn latest_parameter_value(&self, id: u32) -> Option<ParameterMirrorEntry> {
        self.internal
            .as_ref()
            .and_then(|i| i.latest_parameter_value(id))
    }

    /// Read the latest current-revision mirrored value for parameter `id` from one specific
    /// [`ParameterFeedbackSource`].
    pub fn latest_parameter_value_for(
        &self,
        source: ParameterFeedbackSource,
        id: u32,
    ) -> Option<ParameterMirrorEntry> {
        self.internal
            .as_ref()
            .and_then(|i| i.latest_parameter_value_for(source, id))
    }

    /// Return revision, generation, and overflow statistics for the bounded parameter mirror.
    pub fn parameter_mirror_stats(&self) -> ParameterMirrorStats {
        self.internal
            .as_ref()
            .map(|i| i.parameter_mirror_stats())
            .unwrap_or_default()
    }

    /// Drain the ordered log of parameter-edit gestures the plugin's editor has reported since
    /// the last call.
    ///
    /// This is the richer superset of [`Self::get_parameter_changes`]: rather than just the
    /// value changes, it preserves the begin/change/end ordering of each gesture, so the host
    /// can tell a deliberate, completed edit (`BeginGesture` … `ValueChange`* … `EndGesture`)
    /// from a stream of intermediate drag values. Poll it regularly (e.g. each UI frame) while
    /// the editor is open; an empty vector means nothing was reported. Works across process
    /// isolation — gestures are marshalled back from the helper.
    ///
    /// See [`ParameterEdit`] / [`ParameterEditKind`].
    pub fn take_parameter_edits(&mut self) -> Vec<ParameterEdit> {
        self.internal
            .as_mut()
            .map(|i| i.take_parameter_edits())
            .unwrap_or_default()
    }

    /// Drain ordered requests the plugin reported through `IComponentHandler2`.
    pub fn take_host_notifications(&mut self) -> Vec<HostNotification> {
        self.internal
            .as_mut()
            .map(|i| i.take_host_notifications())
            .unwrap_or_default()
    }

    /// Diagnostic drain for blocks sent through VST3's `IDataExchangeHandler`.
    ///
    /// Ordinary foreground controller delivery already runs automatically (with bounded per-tick
    /// work and without diagnostic copies) inside [`Self::service_host_requests`] and
    /// [`ControlLink::service`]. Call this method on the plug-in's control/UI thread when you
    /// also want owned copies of pending foreground blocks or buffered background snapshots for
    /// inspection/testing. Storage is bounded; when the host-side snapshot sink is full, oldest
    /// snapshots are dropped while controller delivery continues.
    pub fn take_data_exchange_blocks(&mut self) -> Vec<DataExchangeBlock> {
        self.internal
            .as_mut()
            .map(|i| i.take_data_exchange_blocks())
            .unwrap_or_default()
    }

    /// Execute a plugin context-menu entry previously received through
    /// [`Self::take_host_notifications`].
    ///
    /// A popup can be completed once. Calling this invokes the plugin-provided
    /// `IContextMenuTarget` on the plugin control/UI thread and releases all targets retained for
    /// that popup.
    pub fn execute_context_menu_item(&mut self, menu_id: u64, item_id: u32) -> Result<()> {
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .execute_context_menu_item(menu_id, item_id)
    }

    /// Dismiss a pending plugin context menu and release its retained targets.
    pub fn dismiss_context_menu(&mut self, menu_id: u64) -> Result<()> {
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .dismiss_context_menu(menu_id)
    }

    /// Take the flags the plugin raised via `IComponentHandler::restartComponent` since the
    /// last call — its way of saying "something about me changed, re-read it".
    ///
    /// Poll this next to [`Self::take_parameter_edits`] (e.g. each UI frame). See
    /// [`RestartFlags`] for what each one asks of the host. Returns an empty set for a plugin
    /// that hasn't raised anything. Works across process isolation.
    pub fn take_restart_flags(&mut self) -> RestartFlags {
        self.internal
            .as_mut()
            .map(|i| i.take_restart_flags())
            .unwrap_or_default()
    }

    /// Stop rebuilding the MIDI-mapping and program-change tables inside this `Plugin`'s calls,
    /// for a host that holds it behind a lock the audio thread takes. A restart, a request that
    /// invalidates them, a state restore, [`Self::set_program_data`], [`Self::set_unit_data`]
    /// and a [`Self::select_program`] of a unit the table lacks only mark them stale, and the
    /// host rebuilds them without the lock: [`ControlLink::take_cache_rebuild`] or
    /// [`Self::take_cache_rebuild`], [`CacheRebuild::build`] with the lock released, and
    /// [`Self::install_caches`] under it. Until then MIDI is routed by the old tables, and such
    /// a `select_program` fails as for an unknown unit. Call it on the thread that loaded the
    /// plugin. Does nothing for an isolated plugin.
    pub fn defer_cache_rebuilds(&mut self) {
        if let Some(internal) = self.internal.as_mut() {
            internal.defer_cache_rebuilds();
        }
    }

    /// Take the tables marked stale since the last rebuild, or `None` when none is, the plugin
    /// is isolated, or the call is off the thread that loaded it. Call
    /// [`Self::take_restart_flags`] first, which marks them. Reads the event input bus count.
    pub fn take_cache_rebuild(&mut self) -> Option<CacheRebuild> {
        self.internal.as_mut()?.take_cache_rebuild()
    }

    /// Swap in the tables `built` holds, each only over an older one, and hand back what they
    /// replaced, to be dropped after releasing the lock. A table that could not be built, and
    /// one a restart marked stale again while it was being built, stays stale for the next
    /// [`Self::take_cache_rebuild`]. Neither allocates nor frees, so it holds the lock only for
    /// the swap.
    pub fn install_caches(&mut self, built: BuiltCaches) -> ReplacedCaches {
        match self.internal.as_mut() {
            Some(internal) => internal.install_caches(built),
            None => built.into(),
        }
    }

    /// Service pending host requests on the caller's control thread.
    ///
    /// First delivers the component↔controller messages the plugin sent from other threads
    /// since the last call (they wait in a bounded queue until then) and pumps a bounded batch
    /// of foreground VST3 Data Exchange blocks without diagnostic-copy overhead, so any restart
    /// the controller raises in answer to either is included in the returned flags. Call it each
    /// UI tick. See `docs/explanation/threading.md`.
    ///
    /// Latency and I/O requests are applied through the required stop/deactivate/reactivate
    /// lifecycle. The returned flags still describe every request; in particular,
    /// [`RestartFlags::reload_component`] means the caller must replace this plugin instance.
    /// A latency or IO restart [`ControlLink::take_restart_flags`] took is applied here too,
    /// though it is not returned again: the link reported it.
    pub fn service_host_requests(&mut self) -> Result<RestartFlags> {
        let flags = self
            .internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .service_host_requests()?;
        self.sync_live_info();
        Ok(flags)
    }

    /// Take the MIDI events the plugin has emitted (e.g. from an arpeggiator or MPE
    /// controller) since the last call, draining the internal buffer.
    ///
    /// Output MIDI is captured while the plugin processes audio, so poll this regularly
    /// (e.g. each UI frame) while the plugin is playing; an empty vector means the plugin
    /// emitted nothing. This works for process-isolated plugins too — emitted events are
    /// marshalled back alongside each processed block.
    ///
    /// The buffer is capped at 4096 events: if you never poll while a chatty plugin keeps
    /// emitting, the oldest events are dropped (silently) to bound memory.
    pub fn take_output_midi(&self) -> Vec<MidiEvent> {
        self.internal
            .as_ref()
            .map(|i| {
                i.take_output_events()
                    .into_iter()
                    .filter_map(|event| event.to_midi())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Take every event the plugin has emitted, preserving SysEx and all VST3 event variants.
    pub fn take_output_events(&self) -> Vec<crate::midi::OutputEvent> {
        self.internal
            .as_ref()
            .map(|i| i.take_output_events())
            .unwrap_or_default()
    }

    /// Get a `Send` handle for draining emitted MIDI from another thread without locking the
    /// audio thread (see [`OutputMidiConsumer`]). Returns `None` for an unloaded plugin or the
    /// process-isolation path. Useful with [`RealtimePluginRunner`](crate::RealtimePluginRunner):
    /// take the handle, move the plugin into the runner, and poll it from your UI thread while
    /// the audio thread renders.
    pub fn output_midi_handle(&self) -> Option<OutputMidiConsumer> {
        self.internal.as_ref().and_then(|i| i.output_midi_handle())
    }

    /// Get a lock-free handle for draining all emitted VST3 events.
    pub fn output_event_handle(&self) -> Option<OutputEventConsumer> {
        self.internal.as_ref().and_then(|i| i.output_event_handle())
    }

    /// Save the plugin's current state (parameters, internal settings, loaded preset) to
    /// an opaque byte blob.
    ///
    /// The blob is a versioned envelope holding the two streams VST3 defines — the component's
    /// state and, for a plugin whose controller is a separate object, the controller's — not a
    /// bare copy of either. Treat it as opaque and pair it with the plugin's identity
    /// ([`PluginInfo::uid`]); it only means something to the same plugin, and only
    /// [`Self::load_state`] can unpack it. (Blobs written by older releases, which were the raw
    /// component stream, still load.) Persist it to restore a patch later, or to snapshot a
    /// session. Call this on the main thread (see the
    /// [threading model](https://docs.rs/vst3-host)). For a blob other VST3 hosts can read,
    /// use [`Self::save_vstpreset`].
    ///
    /// Works both in-process and across process isolation (the state blob is marshalled over
    /// the IPC boundary). Returns an error for plugins that don't implement state saving.
    pub fn save_state(&self) -> Result<Vec<u8>> {
        self.internal
            .as_ref()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .save_state()
    }

    /// Restore plugin state from a blob produced by [`Self::save_state`] on the *same*
    /// plugin. Applies to both the processor and the controller, so parameter values and
    /// the editor reflect the restored state.
    ///
    /// Passing bytes from a different plugin has undefined results (the plugin decides what
    /// to do with bytes it doesn't recognize). Call this on the main thread.
    ///
    /// The plugin is told this is a project/session restore ([`StateContext::Project`]). Use
    /// [`Self::load_state_with_context`] when the bytes came from a preset file instead.
    pub fn load_state(&mut self, data: &[u8]) -> Result<()> {
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .load_state(data)
    }

    /// Restore plugin state as [`Self::load_state`] does, and tell the plugin where the bytes
    /// came from.
    ///
    /// VST3 plugins can read the context off the stream they are given (the SDK's
    /// `Vst::Helpers::isProjectState()` does exactly that) and restore differently for a
    /// session than for a preset. [`Self::load_vstpreset`] and [`Self::load_preset`] already
    /// pass [`StateContext::Preset`] with the file they read; reach for this directly when
    /// your host holds preset bytes it loaded some other way.
    ///
    /// Works both in-process and across process isolation — an isolated plugin's `setState`
    /// sees the same attributes.
    pub fn load_state_with_context(&mut self, data: &[u8], context: &StateContext) -> Result<()> {
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .load_state_with_context(data, context)
    }

    /// Save this plugin's state to a file as a [`PluginPreset`] (JSON: the plugin's `uid`
    /// and name plus the opaque state blob). The embedded `uid` lets [`Self::load_preset`]
    /// reject a preset saved from a different plugin.
    pub fn save_preset<P: AsRef<std::path::Path>>(&self, path: P) -> Result<()> {
        let info = self.info();
        let preset = PluginPreset {
            uid: info.uid.clone(),
            plugin_name: info.name.clone(),
            state: self.save_state()?,
        };
        let json = serde_json::to_vec_pretty(&preset)
            .map_err(|e| Error::Other(format!("serialize preset: {e}")))?;
        std::fs::write(path, json).map_err(|e| Error::Other(format!("write preset: {e}")))?;
        Ok(())
    }

    /// Load a [`PluginPreset`] file written by [`Self::save_preset`] and apply its state.
    /// Returns an error if the preset's `uid` doesn't match this plugin (loading another
    /// plugin's state is undefined).
    ///
    /// The plugin sees this as a preset load ([`StateContext::Preset`]) carrying `path`, not
    /// as a session restore.
    pub fn load_preset<P: AsRef<std::path::Path>>(&mut self, path: P) -> Result<()> {
        let path = path.as_ref();
        let bytes = std::fs::read(path).map_err(|e| Error::Other(format!("read preset: {e}")))?;
        let preset: PluginPreset = serde_json::from_slice(&bytes)
            .map_err(|e| Error::Other(format!("parse preset: {e}")))?;
        if !self.accepts_state_class_id(&preset.uid)? {
            return Err(Error::Other(format!(
                "preset is for a different plugin ({}, expected {})",
                preset.plugin_name,
                self.info().name
            )));
        }
        self.load_state_with_context(&preset.state, &StateContext::preset_from_path(path))
    }

    /// Save this plugin's state to a standard Steinberg `.vstpreset` file.
    ///
    /// Unlike [`Self::save_preset`] (a JSON wrapper specific to this library), the
    /// `.vstpreset` container is the interchange format shared by VST3 hosts and plugins, so
    /// the file can be read by other hosts (and by the plugin's own preset browser). It wraps
    /// the component and optional controller streams from [`Self::save_state`] in `"Comp"` and
    /// `"Cont"` chunks, tagged with this plugin's class id ([`PluginInfo::uid`]) so a loader can
    /// reject presets from a different plugin. Call this on the main thread.
    pub fn save_vstpreset<P: AsRef<std::path::Path>>(&self, path: P) -> Result<()> {
        let state = decode_state_snapshot(&self.save_state()?)?;
        let bytes = vstpreset::build(
            &self.info().uid,
            &state.component,
            state.controller.as_deref(),
        )?;
        std::fs::write(path, bytes).map_err(|e| Error::Other(format!("write vstpreset: {e}")))?;
        Ok(())
    }

    /// Load a Steinberg `.vstpreset` file and apply its component and controller state.
    ///
    /// Parses the `.vstpreset` container written by [`Self::save_vstpreset`] (or another VST3
    /// host), extracts the `"Comp"` and optional `"Cont"` chunks and passes them to
    /// [`Self::load_state`]. Returns an error if the file's magic is invalid, or if its class
    /// id doesn't match this plugin (loading another plugin's state is undefined). Call this
    /// on the main thread.
    ///
    /// The plugin is told this is a preset load ([`StateContext::Preset`]) and is given the
    /// file's full path, the way a DAW's preset browser would — not the project-restore
    /// context [`Self::load_state`] uses.
    pub fn load_vstpreset<P: AsRef<std::path::Path>>(&mut self, path: P) -> Result<()> {
        let path = path.as_ref();
        let bytes =
            std::fs::read(path).map_err(|e| Error::Other(format!("read vstpreset: {e}")))?;
        let parsed = vstpreset::parse(&bytes)?;
        if !self.accepts_state_class_id(&parsed.class_id)? {
            return Err(Error::Other(format!(
                "vstpreset is for a different plugin (class id {}, expected {})",
                parsed.class_id,
                self.info().uid
            )));
        }
        let state = encode_state_snapshot(&StateSnapshot {
            component: parsed.component_state,
            controller: parsed.controller_state,
        })?;
        self.load_state_with_context(&state, &StateContext::preset_from_path(path))
    }

    /// Accept the current class id or a retired id which this bundle's moduleinfo declares as
    /// replaced by the current class. This is deliberately evaluated from validated bundle
    /// metadata rather than trusting a preset to name its own replacement.
    fn accepts_state_class_id(&self, candidate: &str) -> Result<bool> {
        if crate::internal::utils::class_uid_matches(&self.info().uid, candidate) {
            return Ok(true);
        }
        Ok(self.compatibility.iter().any(|mapping| {
            crate::internal::utils::class_uid_matches(&mapping.new_class_id, &self.info().uid)
                && mapping
                    .old_class_ids
                    .iter()
                    .any(|old| crate::internal::utils::class_uid_matches(old, candidate))
        }))
    }

    /// The OS process id of the isolated helper hosting this plugin, or `None` if it runs
    /// in-process. Useful for monitoring an isolated plugin's resource use.
    pub fn isolation_pid(&self) -> Option<u32> {
        self.internal.as_ref().and_then(|i| i.helper_pid())
    }

    /// How many times this plugin has been recovered (helper respawned + reloaded), via either
    /// [`Self::recover`] or automatic recovery ([`Vst3HostBuilder::auto_recover_plugins`]).
    ///
    /// A recovery reloads the plugin from defaults — parameter values and loaded state are NOT
    /// replayed. With auto-recover on, a crash is otherwise invisible (the call returns `Ok`),
    /// so poll this count to detect that a reset happened and re-apply a saved
    /// [`save_state`](Self::save_state) snapshot.
    ///
    /// [`Vst3HostBuilder::auto_recover_plugins`]: crate::Vst3HostBuilder::auto_recover_plugins
    pub fn recovery_count(&self) -> u64 {
        self.internal
            .as_ref()
            .map(|i| i.recovery_count())
            .unwrap_or(0)
    }

    /// Total number of output audio channels across the plugin's output buses.
    ///
    /// Reflects the plugin's actual bus layout (mono / stereo / surround / multi-bus), not a
    /// stereo assumption — useful for sizing meters or output buffers. Returns 2 if unknown.
    pub fn output_channel_count(&self) -> usize {
        self.internal
            .as_ref()
            .map(|i| i.output_channel_count())
            .unwrap_or(2)
    }

    /// Poll for an editor resize the plugin requested via VST3's `IPlugFrame` since the last
    /// call, as `(width, height)` in pixels, or `None`.
    ///
    /// Plugins with resizable editors call back to ask the host to resize the window hosting
    /// their view. Poll this on your UI thread (e.g. each frame) while the editor is open and
    /// resize your editor container to match. Only the in-process editor path reports this.
    pub fn take_editor_resize_request(&self) -> Option<(i32, i32)> {
        self.internal
            .as_ref()
            .and_then(|i| i.take_editor_resize_request())
    }

    /// Recover a process-isolated plugin whose helper has crashed.
    ///
    /// When an isolated plugin's helper process dies, calls return [`Error::PluginCrashed`]
    /// and the host itself stays alive. This respawns the helper and reloads the plugin
    /// from the same path and audio settings, restarting processing if it was running.
    ///
    /// **The reloaded plugin starts from its default state** — parameter values and any
    /// loaded preset are lost. Snapshot with [`Self::save_state`] beforehand and
    /// [`Self::load_state`] after recovering to preserve them. Returns an error for
    /// in-process plugins (an in-process crash takes down the whole host) and if the
    /// reload itself fails.
    pub fn recover(&mut self) -> Result<()> {
        self.internal
            .as_mut()
            .ok_or_else(|| Error::Other("Plugin not initialized".to_string()))?
            .recover()
    }
}

/// Highest value a 7-bit MIDI data byte can carry.
const MIDI_DATA_MAX: u8 = 127;

/// Highest value a 14-bit MIDI pitch-bend can carry.
const MIDI_PITCH_BEND_MAX: u16 = 16383;

fn validate_note(note: u8) -> Result<()> {
    if note > MIDI_DATA_MAX {
        return Err(Error::MidiError(format!("Invalid note number: {}", note)));
    }
    Ok(())
}

fn validate_velocity(velocity: u8) -> Result<()> {
    if velocity > MIDI_DATA_MAX {
        return Err(Error::MidiError(format!("Invalid velocity: {}", velocity)));
    }
    Ok(())
}

fn validate_controller(controller: u8) -> Result<()> {
    if controller > MIDI_DATA_MAX {
        return Err(Error::MidiError(format!(
            "Invalid controller number: {}",
            controller
        )));
    }
    Ok(())
}

fn validate_cc_value(value: u8) -> Result<()> {
    if value > MIDI_DATA_MAX {
        return Err(Error::MidiError(format!("Invalid CC value: {}", value)));
    }
    Ok(())
}

fn validate_pressure(pressure: u8) -> Result<()> {
    if pressure > MIDI_DATA_MAX {
        return Err(Error::MidiError(format!(
            "Invalid pressure value: {}",
            pressure
        )));
    }
    Ok(())
}

/// Range-check every data field of a [`MidiEvent`] before it reaches a plugin.
///
/// `MidiEvent`'s fields are plain `u8`/`u16`, so nothing stops a caller from building an
/// out-of-spec event by hand. The conversion below this layer masks nothing: a note of `255`
/// becomes a `255` pitch in the VST3 event, a velocity of `255` becomes `2.008` where the
/// spec's maximum is `1.0`, and a legacy CC value of `200` becomes a *negative* MIDI byte
/// once cast to `c_char`. Reject them here, with the same messages the typed senders use.
///
/// The match below has no wildcard arm on purpose: `MidiEvent` is `#[non_exhaustive]` only to
/// downstream crates, so a variant added here fails to compile until it states its own ranges.
fn validate_midi_event(event: &MidiEvent) -> Result<()> {
    match *event {
        MidiEvent::NoteOn { note, velocity, .. } | MidiEvent::NoteOff { note, velocity, .. } => {
            validate_note(note)?;
            validate_velocity(velocity)
        }
        MidiEvent::ControlChange {
            controller, value, ..
        } => {
            validate_controller(controller)?;
            validate_cc_value(value)
        }
        MidiEvent::ProgramChange { program, .. } => {
            if program > MIDI_DATA_MAX {
                return Err(Error::MidiError(format!(
                    "Invalid program number: {}",
                    program
                )));
            }
            Ok(())
        }
        MidiEvent::PitchBend { value, .. } => {
            if value > MIDI_PITCH_BEND_MAX {
                return Err(Error::MidiError(format!(
                    "Invalid pitch bend value: {} (0-{})",
                    value, MIDI_PITCH_BEND_MAX
                )));
            }
            Ok(())
        }
        MidiEvent::ChannelAftertouch { pressure, .. } => validate_pressure(pressure),
        MidiEvent::PolyAftertouch { note, pressure, .. } => {
            validate_note(note)?;
            validate_pressure(pressure)
        }
    }
}

fn validate_plugin_event(event: &PluginEvent) -> Result<()> {
    if event.bus_index < 0 {
        return Err(Error::MidiError(format!(
            "Invalid event bus index: {}",
            event.bus_index
        )));
    }
    if event.sample_offset < 0 {
        return Err(Error::MidiError(format!(
            "Invalid event sample offset: {}",
            event.sample_offset
        )));
    }
    if !event.ppq_position.is_finite() {
        return Err(Error::MidiError(
            "Event PPQ position must be finite".to_string(),
        ));
    }

    let validate_channel = |channel: i16| {
        if (0..16).contains(&channel) {
            Ok(())
        } else {
            Err(Error::MidiError(format!(
                "Invalid VST3 event channel: {channel}"
            )))
        }
    };
    let validate_pitch = |pitch: i16| {
        if (0..=127).contains(&pitch) {
            Ok(())
        } else {
            Err(Error::MidiError(format!(
                "Invalid VST3 event pitch: {pitch}"
            )))
        }
    };
    let validate_normalized = |name: &str, value: f64| {
        if value.is_finite() && (0.0..=1.0).contains(&value) {
            Ok(())
        } else {
            Err(Error::MidiError(format!(
                "{name} must be finite and normalized to [0.0, 1.0]"
            )))
        }
    };

    match &event.data {
        PluginEventData::NoteOn {
            channel,
            pitch,
            tuning,
            velocity,
            length,
            ..
        } => {
            validate_channel(*channel)?;
            validate_pitch(*pitch)?;
            validate_normalized("note velocity", f64::from(*velocity))?;
            crate::midi::validate_note_tuning_cents(*tuning)?;
            if *length < 0 {
                return Err(Error::MidiError(
                    "note length must be non-negative".to_string(),
                ));
            }
            Ok(())
        }
        PluginEventData::NoteOff {
            channel,
            pitch,
            velocity,
            tuning,
            ..
        } => {
            validate_channel(*channel)?;
            validate_pitch(*pitch)?;
            validate_normalized("note-off velocity", f64::from(*velocity))?;
            crate::midi::validate_note_tuning_cents(*tuning)?;
            Ok(())
        }
        PluginEventData::Data { data_type, bytes } => {
            if *data_type != 0 {
                return Err(Error::MidiError(format!(
                    "Unsupported VST3 data event type: {data_type}"
                )));
            }
            if bytes.len() > MAX_EVENT_PAYLOAD_BYTES {
                return Err(Error::MidiError(format!(
                    "Event payload is {} bytes; maximum is {MAX_EVENT_PAYLOAD_BYTES}",
                    bytes.len()
                )));
            }
            Ok(())
        }
        PluginEventData::PolyPressure {
            channel,
            pitch,
            pressure,
            ..
        } => {
            validate_channel(*channel)?;
            validate_pitch(*pitch)?;
            validate_normalized("poly pressure", f64::from(*pressure))
        }
        PluginEventData::NoteExpressionValue { value, .. } => {
            validate_normalized("note-expression value", *value)
        }
        PluginEventData::NoteExpressionText { text, .. }
        | PluginEventData::Chord { text, .. }
        | PluginEventData::Scale { text, .. } => {
            if text.len() > MAX_EVENT_TEXT_UNITS {
                return Err(Error::MidiError(format!(
                    "Event text is {} UTF-16 units; maximum is {MAX_EVENT_TEXT_UNITS}",
                    text.len()
                )));
            }
            Ok(())
        }
        PluginEventData::NoteExpressionIntValue { .. } => Ok(()),
        PluginEventData::LegacyMidiCcOut { .. } => Err(Error::MidiError(
            "Legacy MIDI CC events are plugin output only".to_string(),
        )),
    }
}

/// Platform-specific window handle
pub struct WindowHandle(pub(crate) *mut std::ffi::c_void);

impl WindowHandle {
    /// Create from a raw window handle
    ///
    /// # Safety
    /// The pointer must be a valid window handle for the platform. On Linux this API currently
    /// selects VST3's `X11EmbedWindowID` contract; a `wl_surface` is not accepted because VST 3.8
    /// Wayland embedding additionally requires host-provided `IWaylandHost`/`IWaylandFrame`
    /// services.
    pub unsafe fn from_raw(handle: *mut std::ffi::c_void) -> Self {
        Self(handle)
    }
}

// Safe Send implementation - the window handle is platform-specific
unsafe impl Send for WindowHandle {}

#[cfg(target_os = "macos")]
impl WindowHandle {
    /// Create from an `NSView` pointer on macOS.
    ///
    /// # Safety
    ///
    /// `view` must be a live `NSView` that stays alive for as long as the editor is attached
    /// to it. [`Plugin::open_editor`] hands the pointer straight to the plugin's
    /// `IPlugView::attached`, which dereferences it; nothing on that path can tell a valid
    /// view from a dangling or foreign pointer.
    pub unsafe fn from_nsview(view: *mut std::ffi::c_void) -> Self {
        Self(view)
    }
}

#[cfg(target_os = "windows")]
impl WindowHandle {
    /// Create from an `HWND` on Windows.
    ///
    /// # Safety
    ///
    /// `hwnd` must be a live window handle that stays valid for as long as the editor is
    /// attached to it. [`Plugin::open_editor`] hands it straight to the plugin's
    /// `IPlugView::attached`, which uses it as a window; nothing on that path validates it.
    pub unsafe fn from_hwnd(hwnd: *mut std::ffi::c_void) -> Self {
        Self(hwnd)
    }
}

#[cfg(target_os = "linux")]
impl WindowHandle {
    /// Create from an X11 window id on Linux (for VST3 `X11EmbedWindowID`).
    ///
    /// The VST3 X11 platform type expects the window id itself as the handle value,
    /// not a pointer to it.
    pub fn from_x11(window_id: u32) -> Self {
        Self(window_id as usize as *mut std::ffi::c_void)
    }
}

/// Build and parse the standard Steinberg `.vstpreset` container format.
///
/// Layout (all multi-byte integers little-endian, matching the SDK's `PresetFile`):
///
/// - Header (48 bytes): magic `b"VST3"` (4) + version `i32` = 1 (4) + 32-char ASCII class
///   id (the plugin's FUID hex) (32) + `i64` byte offset from the start of the file to the
///   chunk list (8).
/// - Body: the chunk payloads, written back to back after the header: required `"Comp"`
///   component state and optional `"Cont"` controller state.
/// - Chunk list (at the header's list offset): magic `b"List"` (4) + entry count `i32` (4),
///   then per entry: 4-byte chunk id + `i64` absolute offset + `i64` size.
mod vstpreset {
    use crate::error::{Error, Result};

    const MAGIC: &[u8; 4] = b"VST3";
    const LIST_MAGIC: &[u8; 4] = b"List";
    const COMPONENT_CHUNK: &[u8; 4] = b"Comp";
    const CONTROLLER_CHUNK: &[u8; 4] = b"Cont";
    const VERSION: i32 = 1;
    const CLASS_ID_LEN: usize = 32;
    const HEADER_SIZE: usize = 4 + 4 + CLASS_ID_LEN + 8;
    const LIST_HEADER_SIZE: usize = 8;
    const ENTRY_SIZE: usize = 20;

    /// A parsed `.vstpreset` container.
    pub(super) struct Parsed {
        /// The 32-char ASCII class id from the header.
        pub class_id: String,
        /// The bytes of the `"Comp"` (component state) chunk.
        pub component_state: Vec<u8>,
        /// The bytes of the optional `"Cont"` (controller state) chunk.
        pub controller_state: Option<Vec<u8>>,
    }

    /// Build a `.vstpreset` file containing component and optional controller state.
    pub(super) fn build(
        class_id: &str,
        component_state: &[u8],
        controller_state: Option<&[u8]>,
    ) -> Result<Vec<u8>> {
        let class_bytes = class_id.as_bytes();
        if class_bytes.len() != CLASS_ID_LEN
            || !class_bytes.iter().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(Error::Other(format!(
                "vstpreset class id must be {CLASS_ID_LEN} ASCII hex chars, got {:?}",
                class_id
            )));
        }

        let comp_offset = HEADER_SIZE as i64;
        let comp_size = component_state.len() as i64;
        let controller_offset = HEADER_SIZE
            .checked_add(component_state.len())
            .ok_or_else(|| Error::Other("vstpreset size overflow".to_string()))?;
        let list_offset = controller_offset
            .checked_add(controller_state.map_or(0, <[u8]>::len))
            .ok_or_else(|| Error::Other("vstpreset size overflow".to_string()))?;
        let entry_count = if controller_state.is_some() { 2 } else { 1 };

        let mut out = Vec::with_capacity(list_offset + LIST_HEADER_SIZE + entry_count * ENTRY_SIZE);
        // Header.
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        out.extend(class_bytes.iter().map(u8::to_ascii_uppercase));
        out.extend_from_slice(&(list_offset as i64).to_le_bytes());
        // Body.
        out.extend_from_slice(component_state);
        if let Some(controller) = controller_state {
            out.extend_from_slice(controller);
        }
        // Chunk list.
        out.extend_from_slice(LIST_MAGIC);
        out.extend_from_slice(&(entry_count as i32).to_le_bytes());
        out.extend_from_slice(COMPONENT_CHUNK);
        out.extend_from_slice(&comp_offset.to_le_bytes());
        out.extend_from_slice(&comp_size.to_le_bytes());
        if let Some(controller) = controller_state {
            out.extend_from_slice(CONTROLLER_CHUNK);
            out.extend_from_slice(&(controller_offset as i64).to_le_bytes());
            out.extend_from_slice(&(controller.len() as i64).to_le_bytes());
        }

        Ok(out)
    }

    /// Parse a `.vstpreset` file, extracting component and optional controller state.
    pub(super) fn parse(bytes: &[u8]) -> Result<Parsed> {
        if bytes.len() < HEADER_SIZE {
            return Err(Error::Other("vstpreset too short for header".to_string()));
        }
        if &bytes[0..4] != MAGIC {
            return Err(Error::Other(format!(
                "bad vstpreset magic: expected {:?}, got {:?}",
                MAGIC,
                &bytes[0..4]
            )));
        }
        let version = read_i32(&bytes[4..8]);
        if version != VERSION {
            return Err(Error::Other(format!(
                "unsupported vstpreset version {version} (expected {VERSION})"
            )));
        }
        let class_id = String::from_utf8(bytes[8..8 + CLASS_ID_LEN].to_vec())
            .map_err(|e| Error::Other(format!("vstpreset class id not UTF-8: {e}")))?;
        if !class_id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(Error::Other(
                "vstpreset class id is not 32 ASCII hex characters".to_string(),
            ));
        }
        let list_offset = read_i64(&bytes[8 + CLASS_ID_LEN..HEADER_SIZE]);
        if list_offset < HEADER_SIZE as i64 || list_offset as usize > bytes.len() {
            return Err(Error::Other(format!(
                "vstpreset chunk-list offset {list_offset} out of bounds (len {})",
                bytes.len()
            )));
        }
        let list = &bytes[list_offset as usize..];
        if list.len() < 8 || &list[0..4] != LIST_MAGIC {
            return Err(Error::Other(
                "vstpreset chunk list missing or malformed".to_string(),
            ));
        }
        let count = read_i32(&list[4..8]);
        if count < 0 {
            return Err(Error::Other("vstpreset negative entry count".to_string()));
        }
        let count = count as usize;
        let list_size = LIST_HEADER_SIZE
            .checked_add(
                count
                    .checked_mul(ENTRY_SIZE)
                    .ok_or_else(|| Error::Other("vstpreset entry count overflow".to_string()))?,
            )
            .ok_or_else(|| Error::Other("vstpreset list size overflow".to_string()))?;
        if list.len() < list_size {
            return Err(Error::Other(
                "vstpreset chunk-list entry truncated".to_string(),
            ));
        }

        let body_end = list_offset as usize;
        let mut cursor = LIST_HEADER_SIZE;
        let mut component_state = None;
        let mut controller_state = None;
        let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(count);
        for _ in 0..count {
            let id = &list[cursor..cursor + 4];
            let offset = read_i64(&list[cursor + 4..cursor + 12]);
            let size = read_i64(&list[cursor + 12..cursor + 20]);
            cursor += ENTRY_SIZE;
            if offset < HEADER_SIZE as i64 || size < 0 {
                return Err(Error::Other(
                    "vstpreset chunk has invalid offset/size".to_string(),
                ));
            }
            let start = usize::try_from(offset)
                .map_err(|_| Error::Other("vstpreset chunk offset overflow".to_string()))?;
            let size = usize::try_from(size)
                .map_err(|_| Error::Other("vstpreset chunk size overflow".to_string()))?;
            let end = start
                .checked_add(size)
                .ok_or_else(|| Error::Other("vstpreset chunk size overflow".to_string()))?;
            if end > body_end {
                return Err(Error::Other(format!(
                    "vstpreset chunk [{start}..{end}] is outside the payload body \
                     [{HEADER_SIZE}..{body_end}]"
                )));
            }
            if ranges
                .iter()
                .any(|&(other_start, other_end)| start < other_end && other_start < end)
            {
                return Err(Error::Other("vstpreset chunk payloads overlap".to_string()));
            }
            ranges.push((start, end));

            match id {
                id if id == COMPONENT_CHUNK => {
                    if component_state.is_some() {
                        return Err(Error::Other(
                            "vstpreset has duplicate component chunks".to_string(),
                        ));
                    }
                    component_state = Some(bytes[start..end].to_vec());
                }
                id if id == CONTROLLER_CHUNK => {
                    if controller_state.is_some() {
                        return Err(Error::Other(
                            "vstpreset has duplicate controller chunks".to_string(),
                        ));
                    }
                    controller_state = Some(bytes[start..end].to_vec());
                }
                _ => {}
            }
        }
        let component_state = component_state.ok_or_else(|| {
            Error::Other("vstpreset has no component (\"Comp\") chunk".to_string())
        })?;
        Ok(Parsed {
            class_id,
            component_state,
            controller_state,
        })
    }

    fn read_i32(b: &[u8]) -> i32 {
        i32::from_le_bytes([b[0], b[1], b[2], b[3]])
    }

    fn read_i64(b: &[u8]) -> i64 {
        i64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
    }
}

#[cfg(test)]
mod public_surface_tests {
    use super::*;

    /// A `Plugin` with no backing implementation. Enough to exercise the checks the public
    /// surface performs *before* it reaches into `internal`.
    fn unloaded_plugin() -> Plugin {
        Plugin {
            info: PluginInfo {
                path: std::path::PathBuf::from("/none.vst3"),
                name: "None".to_string(),
                vendor: String::new(),
                version: String::new(),
                category: String::new(),
                uid: String::new(),
                audio_inputs: 0,
                audio_outputs: 2,
                has_midi_input: true,
                has_midi_output: false,
                has_gui: false,
            },
            compatibility: Vec::new(),
            is_processing: false,
            sample_rate: 44_100.0,
            block_size: 512,
            audio_levels: Arc::new(Mutex::new(AudioLevels::new(2))),
            parameter_change_callback: None,
            audio_callback: None,
            internal: None,
        }
    }

    /// A struct literal that ends in `..Default::default()` builds a unit of the root, and the
    /// default itself is the root: parent `-1`, no program list. Breaks by a default parented
    /// to unit `0`, which makes the root its own child.
    #[test]
    fn a_default_unit_is_the_root() {
        let root = PluginUnit::default();
        assert_eq!((root.id, root.parent_id), (0, -1));
        assert_eq!(root.program_list_id, None);
        let child = PluginUnit {
            id: 1,
            parent_id: 0,
            name: "Osc".to_string(),
            ..Default::default()
        };
        assert!(child.programs.is_empty() && child.program_attributes.is_empty());
    }

    /// The "not processing" rejection happens once per block on the audio thread, so it must
    /// be the allocation-free unit variant rather than a freshly formatted `Error::Other`.
    #[test]
    fn process_audio_while_stopped_is_the_allocation_free_variant() {
        let mut plugin = unloaded_plugin();
        let mut buffers = AudioBuffers::new(0, 2, 64, 44_100.0);
        let err = plugin
            .process_audio(&mut buffers)
            .expect_err("processing is stopped");
        assert!(
            matches!(err, Error::NotProcessing),
            "expected Error::NotProcessing, got {err:?}"
        );
    }

    /// `send_midi_event`/`send_midi_event_at` used to forward whatever a caller built by hand,
    /// so an out-of-range field reached the VST3 conversion unmasked (velocity 255 → 2.008
    /// where the spec maximum is 1.0; a legacy CC value of 200 → a negative MIDI byte).
    #[test]
    fn send_midi_event_rejects_out_of_range_fields() {
        let mut plugin = unloaded_plugin();
        let bad = [
            MidiEvent::NoteOn {
                channel: MidiChannel::Ch1,
                note: 255,
                velocity: 100,
            },
            MidiEvent::NoteOn {
                channel: MidiChannel::Ch1,
                note: 60,
                velocity: 255,
            },
            MidiEvent::NoteOff {
                channel: MidiChannel::Ch1,
                note: 128,
                velocity: 0,
            },
            MidiEvent::ControlChange {
                channel: MidiChannel::Ch1,
                controller: 200,
                value: 0,
            },
            MidiEvent::ControlChange {
                channel: MidiChannel::Ch1,
                controller: 1,
                value: 200,
            },
            MidiEvent::ProgramChange {
                channel: MidiChannel::Ch1,
                program: 200,
            },
            MidiEvent::PitchBend {
                channel: MidiChannel::Ch1,
                value: 16_384,
            },
            MidiEvent::ChannelAftertouch {
                channel: MidiChannel::Ch1,
                pressure: 200,
            },
            MidiEvent::PolyAftertouch {
                channel: MidiChannel::Ch1,
                note: 200,
                pressure: 1,
            },
            MidiEvent::PolyAftertouch {
                channel: MidiChannel::Ch1,
                note: 60,
                pressure: 200,
            },
        ];
        for event in bad {
            for err in [
                plugin.send_midi_event(event).expect_err("out of range"),
                plugin
                    .send_midi_event_at(event, 0)
                    .expect_err("out of range"),
            ] {
                assert!(
                    matches!(err, Error::MidiError(_)),
                    "expected a MidiError for {event:?}, got {err:?}"
                );
            }
        }
    }

    /// In-range events pass validation and fail later, at the uninitialized plugin — proof the
    /// check rejects the field values and not the events themselves.
    #[test]
    fn send_midi_event_accepts_in_range_fields() {
        let mut plugin = unloaded_plugin();
        let ok = [
            MidiEvent::NoteOn {
                channel: MidiChannel::Ch1,
                note: 127,
                velocity: 127,
            },
            MidiEvent::ControlChange {
                channel: MidiChannel::Ch1,
                controller: 127,
                value: 127,
            },
            MidiEvent::ProgramChange {
                channel: MidiChannel::Ch1,
                program: 127,
            },
            MidiEvent::PitchBend {
                channel: MidiChannel::Ch1,
                value: 16_383,
            },
            MidiEvent::ChannelAftertouch {
                channel: MidiChannel::Ch1,
                pressure: 127,
            },
            MidiEvent::PolyAftertouch {
                channel: MidiChannel::Ch1,
                note: 127,
                pressure: 127,
            },
        ];
        for event in ok {
            let err = plugin.send_midi_event(event).expect_err("no plugin loaded");
            assert!(
                matches!(err, Error::Other(_)),
                "expected the uninitialized-plugin error for {event:?}, got {err:?}"
            );
        }
    }

    /// `note_on`/`note_on_at` mint a per-voice id, and skipped the range check its
    /// `send_midi_note` sibling performs.
    #[test]
    fn note_on_rejects_out_of_range_note_and_velocity() {
        let mut plugin = unloaded_plugin();
        for (note, velocity) in [(128, 100), (60, 128), (255, 255)] {
            let err = plugin
                .note_on(MidiChannel::Ch1, note, velocity)
                .expect_err("out of range");
            assert!(
                matches!(err, Error::MidiError(_)),
                "expected a MidiError for note {note} velocity {velocity}, got {err:?}"
            );
            let err = plugin
                .note_on_at(MidiChannel::Ch1, note, velocity, 0)
                .expect_err("out of range");
            assert!(matches!(err, Error::MidiError(_)), "got {err:?}");
        }
    }
}

#[cfg(test)]
mod output_midi_consumer_tests {
    use super::*;

    fn note(n: u8) -> MidiEvent {
        MidiEvent::NoteOn {
            channel: MidiChannel::Ch1,
            note: n,
            velocity: 100,
        }
    }

    #[test]
    fn drains_in_order_and_drops_oldest_when_full() {
        let q = Arc::new(ArrayQueue::new(2));
        let consumer = OutputMidiConsumer::from_queue(q.clone());

        // force_push mirrors what process() does: when full, the oldest is dropped.
        q.force_push(note(60).into());
        q.force_push(note(61).into());
        q.force_push(note(62).into()); // capacity 2 → drops note 60

        assert_eq!(consumer.drain(), vec![note(61), note(62)]);
        // Drained: now empty.
        assert_eq!(consumer.pop(), None);
        assert_eq!(consumer.drain(), vec![]);
    }

    #[test]
    fn handle_is_send_and_shares_the_queue_across_threads() {
        let q = Arc::new(ArrayQueue::new(8));
        let consumer = OutputMidiConsumer::from_queue(q.clone());
        // Push from another thread (the audio side is a different thread in practice).
        let producer = q.clone();
        std::thread::spawn(move || {
            producer.force_push(note(64).into());
        })
        .join()
        .unwrap();
        assert_eq!(consumer.pop(), Some(note(64)));
    }
}

#[cfg(test)]
mod vstpreset_tests {
    use super::{
        decode_state_snapshot, encode_state_snapshot, vstpreset, StateSnapshot,
        STATE_SNAPSHOT_MAGIC,
    };

    const TEST_CLASS_ID: &str = "0123456789ABCDEF0123456789ABCDEF";

    #[test]
    fn build_parse_round_trip() {
        let state = b"opaque plugin state \x00\x01\x02\xff bytes".to_vec();
        let controller = b"controller-only state".to_vec();
        let bytes = vstpreset::build(TEST_CLASS_ID, &state, Some(&controller)).expect("build");

        // Sanity-check the header layout.
        assert_eq!(&bytes[0..4], b"VST3");
        assert_eq!(
            i32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            1
        );
        assert_eq!(&bytes[8..40], TEST_CLASS_ID.as_bytes());

        let parsed = vstpreset::parse(&bytes).expect("parse");
        assert_eq!(parsed.class_id, TEST_CLASS_ID);
        assert_eq!(parsed.component_state, state);
        assert_eq!(parsed.controller_state, Some(controller));
    }

    #[test]
    fn round_trip_empty_state() {
        let bytes = vstpreset::build(TEST_CLASS_ID, &[], None).expect("build");
        let parsed = vstpreset::parse(&bytes).expect("parse");
        assert_eq!(parsed.class_id, TEST_CLASS_ID);
        assert!(parsed.component_state.is_empty());
        assert!(parsed.controller_state.is_none());
    }

    #[test]
    fn round_trip_empty_controller_state() {
        let bytes = vstpreset::build(TEST_CLASS_ID, b"component", Some(&[])).expect("build");
        let parsed = vstpreset::parse(&bytes).expect("parse");
        assert_eq!(parsed.controller_state, Some(Vec::new()));
    }

    #[test]
    fn build_rejects_wrong_length_class_id() {
        assert!(vstpreset::build("short", b"x", None).is_err());
        assert!(vstpreset::build("Z123456789ABCDEF0123456789ABCDEF", b"x", None).is_err());
    }

    #[test]
    fn parse_rejects_bad_magic() {
        let mut bytes = vstpreset::build(TEST_CLASS_ID, b"x", None).expect("build");
        bytes[0] = b'X';
        assert!(vstpreset::parse(&bytes).is_err());
    }

    #[test]
    fn parse_rejects_truncated_header() {
        assert!(vstpreset::parse(b"VST3").is_err());
    }

    #[test]
    fn parse_rejects_out_of_bounds_list_offset() {
        let mut bytes = vstpreset::build(TEST_CLASS_ID, b"hello", None).expect("build");
        // Corrupt the list offset (bytes 40..48) to point past the end.
        let bad = (bytes.len() as i64 + 100).to_le_bytes();
        bytes[40..48].copy_from_slice(&bad);
        assert!(vstpreset::parse(&bytes).is_err());
    }

    #[test]
    fn parser_accepts_unknown_chunk_and_controller_before_component() {
        let comp = b"component";
        let cont = b"controller";
        let unknown = b"metadata";
        let body_len = comp.len() + cont.len() + unknown.len();
        let list_offset = 48 + body_len;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"VST3");
        bytes.extend_from_slice(&1i32.to_le_bytes());
        bytes.extend_from_slice(TEST_CLASS_ID.as_bytes());
        bytes.extend_from_slice(&(list_offset as i64).to_le_bytes());
        bytes.extend_from_slice(comp);
        bytes.extend_from_slice(cont);
        bytes.extend_from_slice(unknown);
        bytes.extend_from_slice(b"List");
        bytes.extend_from_slice(&3i32.to_le_bytes());
        for (id, offset, state) in [
            (b"Cont", 48 + comp.len(), cont.as_slice()),
            (b"Info", 48 + comp.len() + cont.len(), unknown.as_slice()),
            (b"Comp", 48, comp.as_slice()),
        ] {
            bytes.extend_from_slice(id);
            bytes.extend_from_slice(&(offset as i64).to_le_bytes());
            bytes.extend_from_slice(&(state.len() as i64).to_le_bytes());
        }
        let parsed = vstpreset::parse(&bytes).expect("parse");
        assert_eq!(parsed.component_state, comp);
        assert_eq!(parsed.controller_state.as_deref(), Some(cont.as_slice()));
    }

    #[test]
    fn parser_rejects_duplicate_or_overlapping_chunks() {
        let mut duplicate =
            vstpreset::build(TEST_CLASS_ID, b"component", Some(b"controller")).expect("build");
        let list_offset = i64::from_le_bytes(duplicate[40..48].try_into().unwrap()) as usize;
        duplicate[list_offset + 28..list_offset + 32].copy_from_slice(b"Comp");
        assert!(vstpreset::parse(&duplicate).is_err());

        let mut overlap =
            vstpreset::build(TEST_CLASS_ID, b"component", Some(b"controller")).expect("build");
        let list_offset = i64::from_le_bytes(overlap[40..48].try_into().unwrap()) as usize;
        let comp_offset = i64::from_le_bytes(
            overlap[list_offset + 12..list_offset + 20]
                .try_into()
                .unwrap(),
        );
        overlap[list_offset + 32..list_offset + 40]
            .copy_from_slice(&(comp_offset + 1).to_le_bytes());
        assert!(vstpreset::parse(&overlap).is_err());
    }

    #[test]
    fn state_snapshot_round_trip_and_legacy_component_compatibility() {
        let snapshot = StateSnapshot {
            component: b"component".to_vec(),
            controller: Some(b"controller".to_vec()),
        };
        let bytes = encode_state_snapshot(&snapshot).expect("encode");
        assert!(bytes.starts_with(STATE_SNAPSHOT_MAGIC));
        let decoded = decode_state_snapshot(&bytes).expect("decode");
        assert_eq!(decoded.component, snapshot.component);
        assert_eq!(decoded.controller, snapshot.controller);

        let legacy = decode_state_snapshot(b"old raw component blob").expect("legacy");
        assert_eq!(legacy.component, b"old raw component blob");
        assert!(legacy.controller.is_none());
    }

    #[test]
    fn state_snapshot_rejects_bad_lengths_and_versions() {
        let snapshot = StateSnapshot {
            component: b"component".to_vec(),
            controller: Some(b"controller".to_vec()),
        };
        let mut bytes = encode_state_snapshot(&snapshot).expect("encode");
        bytes[16..20].copy_from_slice(&2u32.to_le_bytes());
        assert!(decode_state_snapshot(&bytes).is_err());

        let mut bytes = encode_state_snapshot(&snapshot).expect("encode");
        bytes[20..24].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode_state_snapshot(&bytes).is_err());
    }
}

#[cfg(test)]
mod restart_flag_tests {
    use super::RestartFlags;
    use vst3::Steinberg::Vst::RestartFlags_ as Flags;

    #[test]
    fn exposes_every_vst3_restart_flag() {
        let bits = Flags::kReloadComponent
            | Flags::kIoChanged
            | Flags::kParamValuesChanged
            | Flags::kLatencyChanged
            | Flags::kParamTitlesChanged
            | Flags::kMidiCCAssignmentChanged
            | Flags::kNoteExpressionChanged
            | Flags::kIoTitlesChanged
            | Flags::kPrefetchableSupportChanged
            | Flags::kRoutingInfoChanged
            | Flags::kKeyswitchChanged
            | Flags::kParamIDMappingChanged;
        let flags = RestartFlags::from_bits(bits);
        assert!(flags.reload_component());
        assert!(flags.io_changed());
        assert!(flags.param_values_changed());
        assert!(flags.latency_changed());
        assert!(flags.param_titles_changed());
        assert!(flags.midi_cc_assignment_changed());
        assert!(flags.note_expression_changed());
        assert!(flags.io_titles_changed());
        assert!(flags.prefetchable_support_changed());
        assert!(flags.routing_info_changed());
        assert!(flags.keyswitch_changed());
        assert!(flags.param_id_mapping_changed());
    }
}
