//! Bounded, versioned shared-memory realtime audio transport for process-isolated plugins.
//!
//! The default isolation path marshals each audio block over the JSON control pipe. That path
//! works on every platform, but serializing audio frames as JSON + base64 allocates per block
//! and competes with control traffic on the pipe.
//!
//! This module separates the audio data plane into a fixed-capacity, versioned shared-memory
//! region negotiated over the existing JSON control transport:
//!
//! - **Fixed shape & bounded copying**: bus counts, channel counts, frame counts, MIDI event
//!   slots, and parameter change slots are capped at explicit compile-time ceilings and
//!   validated at layout creation and peer attachment.
//! - **Zero allocation on the hot path**: [`RealtimeAudioHost::process_audio_buffers`],
//!   [`RealtimeAudioHost::process_bus_audio_buffers`], and [`RealtimeAudioHost::process_block`]
//!   never allocate or free heap memory — including on deadline timeouts, helper crashes,
//!   stale responses, and bounds rejections.
//! - **Explicit failure semantics**: every request carries a monotonic sequence number and
//!   the active [`HelperGeneration`](crate::HelperGeneration). Deadlines, helper death, and
//!   stale sequence/generation replies are detected without hanging indefinitely.
//! - **Platform support**: implemented on Unix (macOS and Linux, via `0600` temp-file-backed
//!   `MAP_SHARED` `mmap`) and Windows (via named pagefile-backed `CreateFileMappingW` +
//!   auto-reset Win32 events). Unsupported platforms return
//!   [`RealtimeIpcError::UnsupportedPlatform`] and retain the existing JSON pipe fallback.
//!
//! Note: this eliminates host-side IPC allocations and JSON serialization overhead, but does
//! not guarantee hard-realtime behavior inside third-party plugin code running in the helper.

use crate::audio::{AudioBuffers, BusAudioBuffers};
use crate::midi::{MidiChannel, MidiEvent, PluginEvent, PluginEventData};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Magic bytes identifying a `vst3-host` shared-memory realtime audio region.
pub const REALTIME_IPC_MAGIC: [u8; 8] = *b"VST3RT01";

/// Binary layout version of the shared-memory realtime audio header.
pub const REALTIME_IPC_VERSION: u32 = 1;

/// Hard upper bound on audio buses per direction in shared-memory realtime IPC.
pub const MAX_RT_BUSES: usize = 8;

/// Hard upper bound on total audio channels per direction in shared-memory realtime IPC.
pub const MAX_RT_CHANNELS: usize = 32;

/// Hard upper bound on frames per audio block in shared-memory realtime IPC.
pub const MAX_RT_FRAMES: usize = 8192;

/// Hard upper bound on timestamped input MIDI events per audio block.
pub const MAX_RT_INPUT_MIDI: usize = 256;

/// Hard upper bound on timestamped output MIDI events per audio block.
pub const MAX_RT_OUTPUT_MIDI: usize = 256;

/// Hard upper bound on sample-accurate input parameter changes per audio block.
pub const MAX_RT_INPUT_PARAMS: usize = 256;

/// Hard upper bound on output parameter changes per audio block.
pub const MAX_RT_OUTPUT_PARAMS: usize = 256;

/// Absolute ceiling on a single shared-memory mapping size (16 MiB).
pub const MAX_RT_MAPPING_BYTES: usize = 16 * 1024 * 1024;

/// Default per-block realtime audio deadline (50 ms).
pub const DEFAULT_RT_BLOCK_DEADLINE: Duration = Duration::from_millis(50);

/// Request flag: ask the helper to drain controller/processor parameter feedback into the
/// block's output parameter buffer.
pub const RT_FLAG_DRAIN_OUTPUT_PARAMS: u32 = 1 << 0;

/// Request mode: flat `AudioBuffers` (single main input bus + single main output bus).
pub(crate) const RT_MODE_FLAT: u32 = 0;

/// Request mode: multi-bus `BusAudioBuffers`.
pub(crate) const RT_MODE_BUSES: u32 = 1;

// Atomic exchange states.
const STATE_IDLE: u32 = 0;
const STATE_REQUEST_PENDING: u32 = 1;
const STATE_PROCESSING: u32 = 2;
const STATE_RESPONSE_READY: u32 = 3;
const STATE_CLOSED: u32 = 4;

// Helper response status codes.
const STATUS_OK: u32 = 0;
const STATUS_NOT_PROCESSING: u32 = 1;
const STATUS_PROCESS_FAILED: u32 = 2;
const STATUS_INVALID_BOUNDS: u32 = 3;
const STATUS_STALE_GENERATION: u32 = 4;
const STATUS_INTERNAL_ERROR: u32 = 5;

// SharedMidiEvent kind tags.
const MIDI_KIND_NOTE_ON: u8 = 1;
const MIDI_KIND_NOTE_OFF: u8 = 2;
const MIDI_KIND_CONTROL_CHANGE: u8 = 3;
const MIDI_KIND_PROGRAM_CHANGE: u8 = 4;
const MIDI_KIND_PITCH_BEND: u8 = 5;
const MIDI_KIND_CHANNEL_AFTERTOUCH: u8 = 6;
const MIDI_KIND_POLY_AFTERTOUCH: u8 = 7;
const MIDI_KIND_TUNED_NOTE_ON: u8 = 8;
const MIDI_KIND_PLUGIN_NOTE_ON: u8 = 9;
const MIDI_KIND_PLUGIN_NOTE_OFF: u8 = 10;
const MIDI_KIND_PLUGIN_POLY_PRESSURE: u8 = 11;
const MIDI_KIND_PLUGIN_LEGACY_CC_OUT: u8 = 12;

/// Returns `true` when shared-memory realtime audio transport is supported on this target OS.
pub const fn is_supported_platform() -> bool {
    cfg!(any(unix, windows))
}

/// Errors returned by the bounded shared-memory realtime audio transport.
///
/// Every hot-path variant carries only fixed-size `Copy` data so returning an error on the
/// audio callback never allocates on the heap.
#[derive(Debug, thiserror::Error)]
pub enum RealtimeIpcError {
    /// Transport configuration or block shape exceeded a hard or negotiated bound.
    #[error("realtime IPC bound exceeded for {field}: requested {requested}, maximum {max}")]
    BoundsExceeded {
        /// Which dimension exceeded its bound.
        field: &'static str,
        /// Requested value.
        requested: usize,
        /// Maximum permitted value.
        max: usize,
    },

    /// Mapping header magic, version, size, or section offsets did not match expectations.
    #[error("invalid realtime IPC layout: {reason}")]
    InvalidLayout {
        /// Static diagnostic reason.
        reason: &'static str,
    },

    /// The helper did not complete the audio block before the configured deadline.
    #[error("realtime IPC audio block exceeded deadline ({0:?})")]
    DeadlineExceeded(Duration),

    /// The helper detached, closed the shared mapping, or crashed.
    #[error("realtime IPC helper disconnected or crashed")]
    HelperDisconnected,

    /// Response or request generation did not match the active helper generation.
    #[error("stale realtime IPC generation: expected {expected}, got {actual}")]
    StaleGeneration {
        /// Expected active helper generation.
        expected: u64,
        /// Observed generation from peer.
        actual: u64,
    },

    /// Response sequence number did not match the in-flight request sequence number.
    #[error("stale realtime IPC sequence: expected {expected}, got {actual}")]
    StaleSequence {
        /// Expected request sequence number.
        expected: u64,
        /// Observed response sequence number.
        actual: u64,
    },

    /// The plugin in the helper is not currently processing (`start_processing` not active).
    #[error("isolated plugin is not processing")]
    NotProcessing,

    /// The plugin's `process()` returned a non-zero VST3 `tresult`.
    #[error("isolated plugin process() failed with code {0:#x}")]
    ProcessFailed(i32),

    /// The shared-memory transport is already faulted and must be re-established via recovery.
    #[error("realtime IPC transport is faulted and requires recovery")]
    TransportFaulted,

    /// The helper reported an internal failure while servicing the block.
    #[error("realtime IPC helper internal error (code {0})")]
    HelperInternalError(i32),

    /// OS-level shared-memory setup failure (control-plane only; never returned on hot path).
    #[error("realtime IPC setup I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Realtime shared-memory transport is not supported on this target platform.
    #[error("realtime IPC shared-memory transport is not supported on this platform")]
    UnsupportedPlatform,
}

/// Fixed-capacity shape limits negotiated for a shared-memory realtime audio mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RealtimeTransportConfig {
    /// Maximum audio input buses represented in the shared buffer (`0..=MAX_RT_BUSES`).
    pub max_input_buses: u32,
    /// Maximum audio output buses represented in the shared buffer (`1..=MAX_RT_BUSES`).
    pub max_output_buses: u32,
    /// Maximum total audio input channels across all input buses (`0..=MAX_RT_CHANNELS`).
    pub max_input_channels: u32,
    /// Maximum total audio output channels across all output buses (`1..=MAX_RT_CHANNELS`).
    pub max_output_channels: u32,
    /// Maximum frames per audio block (`1..=MAX_RT_FRAMES`).
    pub max_frames: u32,
    /// Maximum timestamped input MIDI events per block (`0..=MAX_RT_INPUT_MIDI`).
    pub max_input_midi: u32,
    /// Maximum timestamped output MIDI events per block (`0..=MAX_RT_OUTPUT_MIDI`).
    pub max_output_midi: u32,
    /// Maximum sample-accurate input parameter changes per block (`0..=MAX_RT_INPUT_PARAMS`).
    pub max_input_params: u32,
    /// Maximum output parameter changes per block (`0..=MAX_RT_OUTPUT_PARAMS`).
    pub max_output_params: u32,
}

impl Default for RealtimeTransportConfig {
    fn default() -> Self {
        Self {
            max_input_buses: 2,
            max_output_buses: 2,
            max_input_channels: 4,
            max_output_channels: 4,
            max_frames: 2048,
            max_input_midi: 64,
            max_output_midi: 64,
            max_input_params: 64,
            max_output_params: 64,
        }
    }
}

impl RealtimeTransportConfig {
    /// Size a bounded realtime transport config to accommodate a plugin's channel and block
    /// configuration while staying strictly within the hard crate ceilings.
    pub fn for_plugin(input_channels: usize, output_channels: usize, block_size: usize) -> Self {
        let clamped_in = input_channels.min(MAX_RT_CHANNELS);
        let clamped_out = output_channels.clamp(1, MAX_RT_CHANNELS);
        let clamped_frames = block_size.clamp(1, MAX_RT_FRAMES);
        Self {
            max_input_buses: if clamped_in > 0 { 2 } else { 1 },
            max_output_buses: 2,
            max_input_channels: clamped_in.clamp(2, MAX_RT_CHANNELS) as u32,
            max_output_channels: clamped_out.clamp(2, MAX_RT_CHANNELS) as u32,
            max_frames: clamped_frames as u32,
            max_input_midi: 64,
            max_output_midi: 64,
            max_input_params: 64,
            max_output_params: 64,
        }
    }

    /// Validate all shape limits against the hard ceilings and compute the exact 64-byte-aligned
    /// section offsets and total mapping size.
    pub fn validate(&self) -> Result<RealtimeLayout, RealtimeIpcError> {
        check_max(
            "max_input_buses",
            self.max_input_buses as usize,
            MAX_RT_BUSES,
        )?;
        if self.max_output_buses == 0 {
            return Err(RealtimeIpcError::InvalidLayout {
                reason: "max_output_buses must be at least 1",
            });
        }
        check_max(
            "max_output_buses",
            self.max_output_buses as usize,
            MAX_RT_BUSES,
        )?;
        check_max(
            "max_input_channels",
            self.max_input_channels as usize,
            MAX_RT_CHANNELS,
        )?;
        if self.max_output_channels == 0 {
            return Err(RealtimeIpcError::InvalidLayout {
                reason: "max_output_channels must be at least 1",
            });
        }
        check_max(
            "max_output_channels",
            self.max_output_channels as usize,
            MAX_RT_CHANNELS,
        )?;
        if self.max_input_channels > 0 && self.max_input_buses == 0 {
            return Err(RealtimeIpcError::InvalidLayout {
                reason: "max_input_buses must be at least 1 when max_input_channels > 0",
            });
        }
        if self.max_frames == 0 {
            return Err(RealtimeIpcError::InvalidLayout {
                reason: "max_frames must be at least 1",
            });
        }
        check_max("max_frames", self.max_frames as usize, MAX_RT_FRAMES)?;
        check_max(
            "max_input_midi",
            self.max_input_midi as usize,
            MAX_RT_INPUT_MIDI,
        )?;
        check_max(
            "max_output_midi",
            self.max_output_midi as usize,
            MAX_RT_OUTPUT_MIDI,
        )?;
        check_max(
            "max_input_params",
            self.max_input_params as usize,
            MAX_RT_INPUT_PARAMS,
        )?;
        check_max(
            "max_output_params",
            self.max_output_params as usize,
            MAX_RT_OUTPUT_PARAMS,
        )?;

        let mut cursor = align_up_64(std::mem::size_of::<SharedHeader>())?;

        let input_bus_desc_offset = cursor;
        cursor = advance_aligned(
            cursor,
            self.max_input_buses as usize,
            std::mem::size_of::<SharedBusDesc>(),
        )?;

        let output_bus_desc_offset = cursor;
        cursor = advance_aligned(
            cursor,
            self.max_output_buses as usize,
            std::mem::size_of::<SharedBusDesc>(),
        )?;

        let input_audio_samples = (self.max_input_channels as usize)
            .checked_mul(self.max_frames as usize)
            .ok_or(RealtimeIpcError::InvalidLayout {
                reason: "input audio sample count overflow",
            })?;
        let input_audio_offset = cursor;
        cursor = advance_aligned(cursor, input_audio_samples, std::mem::size_of::<f32>())?;

        let output_audio_samples = (self.max_output_channels as usize)
            .checked_mul(self.max_frames as usize)
            .ok_or(RealtimeIpcError::InvalidLayout {
                reason: "output audio sample count overflow",
            })?;
        let output_audio_offset = cursor;
        cursor = advance_aligned(cursor, output_audio_samples, std::mem::size_of::<f32>())?;

        let input_midi_offset = cursor;
        cursor = advance_aligned(
            cursor,
            self.max_input_midi as usize,
            std::mem::size_of::<SharedMidiEvent>(),
        )?;

        let output_midi_offset = cursor;
        cursor = advance_aligned(
            cursor,
            self.max_output_midi as usize,
            std::mem::size_of::<SharedMidiEvent>(),
        )?;

        let input_param_offset = cursor;
        cursor = advance_aligned(
            cursor,
            self.max_input_params as usize,
            std::mem::size_of::<SharedParamChange>(),
        )?;

        let output_param_offset = cursor;
        let total_bytes = advance_aligned(
            cursor,
            self.max_output_params as usize,
            std::mem::size_of::<SharedParamChange>(),
        )?;

        if total_bytes > MAX_RT_MAPPING_BYTES {
            return Err(RealtimeIpcError::BoundsExceeded {
                field: "total_bytes",
                requested: total_bytes,
                max: MAX_RT_MAPPING_BYTES,
            });
        }

        Ok(RealtimeLayout {
            config: *self,
            total_bytes,
            input_bus_desc_offset,
            output_bus_desc_offset,
            input_audio_offset,
            output_audio_offset,
            input_midi_offset,
            output_midi_offset,
            input_param_offset,
            output_param_offset,
        })
    }
}

fn check_max(field: &'static str, requested: usize, max: usize) -> Result<(), RealtimeIpcError> {
    if requested > max {
        Err(RealtimeIpcError::BoundsExceeded {
            field,
            requested,
            max,
        })
    } else {
        Ok(())
    }
}

fn align_up_64(value: usize) -> Result<usize, RealtimeIpcError> {
    value
        .checked_add(63)
        .map(|v| v & !63)
        .ok_or(RealtimeIpcError::InvalidLayout {
            reason: "layout alignment overflow",
        })
}

fn advance_aligned(
    cursor: usize,
    count: usize,
    elem_size: usize,
) -> Result<usize, RealtimeIpcError> {
    let bytes = count
        .checked_mul(elem_size)
        .ok_or(RealtimeIpcError::InvalidLayout {
            reason: "section byte length overflow",
        })?;
    let end = cursor
        .checked_add(bytes)
        .ok_or(RealtimeIpcError::InvalidLayout {
            reason: "section end offset overflow",
        })?;
    align_up_64(end)
}

/// Validated byte layout of a shared-memory realtime audio mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RealtimeLayout {
    /// Validated capacity configuration.
    pub config: RealtimeTransportConfig,
    /// Exact total byte length of the mapping.
    pub total_bytes: usize,
    /// Byte offset of the input [`SharedBusDesc`] array.
    pub input_bus_desc_offset: usize,
    /// Byte offset of the output [`SharedBusDesc`] array.
    pub output_bus_desc_offset: usize,
    /// Byte offset of the contiguous input `f32` audio region (`channel * max_frames + frame`).
    pub input_audio_offset: usize,
    /// Byte offset of the contiguous output `f32` audio region (`channel * max_frames + frame`).
    pub output_audio_offset: usize,
    /// Byte offset of the input [`SharedMidiEvent`] array.
    pub input_midi_offset: usize,
    /// Byte offset of the output [`SharedMidiEvent`] array.
    pub output_midi_offset: usize,
    /// Byte offset of the input [`SharedParamChange`] array.
    pub input_param_offset: usize,
    /// Byte offset of the output [`SharedParamChange`] array.
    pub output_param_offset: usize,
}

/// Control-plane descriptor transmitted in `HostCommand::AttachRealtimeTransport` so the helper
/// can map the exact shared-memory region created by the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RealtimeTransportDescriptor {
    /// Platform shared-memory identifier (Unix temp file path or Win32 named mapping).
    pub mapping_name: String,
    /// Optional Win32 named auto-reset event signaled when host posts a request.
    #[serde(default)]
    pub request_event_name: Option<String>,
    /// Optional Win32 named auto-reset event signaled when helper posts a response.
    #[serde(default)]
    pub response_event_name: Option<String>,
    /// Exact byte length of the mapping expected by both peers.
    pub total_bytes: u64,
}

/// Fixed-size bus shape descriptor stored in shared memory.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SharedBusDesc {
    /// Starting channel index in the contiguous audio buffer.
    pub channel_offset: u32,
    /// Number of channels in this bus.
    pub channel_count: u32,
    /// Non-zero when the bus is active.
    pub active: u32,
    /// Reserved padding (must be 0).
    pub reserved: u32,
}

/// Fixed-size timestamped MIDI / VST3 event record stored in shared memory.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SharedMidiEvent {
    /// Sample offset within the audio block.
    pub sample_offset: i32,
    /// Event bus index.
    pub bus_index: i32,
    /// Encoded event variant tag.
    pub kind: u8,
    /// 0-based MIDI channel (0..=15).
    pub channel: u8,
    /// First data byte (note / controller / program / pressure).
    pub data1: u8,
    /// Second data byte (velocity / value / value2).
    pub data2: u8,
    /// 16-bit payload (pitch bend value or raw VST3 event flags).
    pub value16: u16,
    /// Event flags.
    pub flags: u16,
    /// Per-note tuning offset in cents (or float velocity/pressure for plugin output).
    pub tuning_cents: f32,
    /// Raw VST3 note id (or -1 if unassigned).
    pub note_id: i32,
}

impl SharedMidiEvent {
    /// Encode a [`MidiEvent`] at `sample_offset` into a fixed-size shared-memory record.
    pub fn from_midi_event(event: MidiEvent, sample_offset: i32) -> Self {
        match event {
            MidiEvent::NoteOn {
                channel,
                note,
                velocity,
            } => Self {
                sample_offset,
                bus_index: 0,
                kind: MIDI_KIND_NOTE_ON,
                channel: channel.as_index(),
                data1: note,
                data2: velocity,
                value16: 0,
                flags: 0,
                tuning_cents: 0.0,
                note_id: -1,
            },
            MidiEvent::NoteOff {
                channel,
                note,
                velocity,
            } => Self {
                sample_offset,
                bus_index: 0,
                kind: MIDI_KIND_NOTE_OFF,
                channel: channel.as_index(),
                data1: note,
                data2: velocity,
                value16: 0,
                flags: 0,
                tuning_cents: 0.0,
                note_id: -1,
            },
            MidiEvent::ControlChange {
                channel,
                controller,
                value,
            } => Self {
                sample_offset,
                bus_index: 0,
                kind: MIDI_KIND_CONTROL_CHANGE,
                channel: channel.as_index(),
                data1: controller,
                data2: value,
                value16: 0,
                flags: 0,
                tuning_cents: 0.0,
                note_id: -1,
            },
            MidiEvent::ProgramChange { channel, program } => Self {
                sample_offset,
                bus_index: 0,
                kind: MIDI_KIND_PROGRAM_CHANGE,
                channel: channel.as_index(),
                data1: program,
                data2: 0,
                value16: 0,
                flags: 0,
                tuning_cents: 0.0,
                note_id: -1,
            },
            MidiEvent::PitchBend { channel, value } => Self {
                sample_offset,
                bus_index: 0,
                kind: MIDI_KIND_PITCH_BEND,
                channel: channel.as_index(),
                data1: 0,
                data2: 0,
                value16: value,
                flags: 0,
                tuning_cents: 0.0,
                note_id: -1,
            },
            MidiEvent::ChannelAftertouch { channel, pressure } => Self {
                sample_offset,
                bus_index: 0,
                kind: MIDI_KIND_CHANNEL_AFTERTOUCH,
                channel: channel.as_index(),
                data1: pressure,
                data2: 0,
                value16: 0,
                flags: 0,
                tuning_cents: 0.0,
                note_id: -1,
            },
            MidiEvent::PolyAftertouch {
                channel,
                note,
                pressure,
            } => Self {
                sample_offset,
                bus_index: 0,
                kind: MIDI_KIND_POLY_AFTERTOUCH,
                channel: channel.as_index(),
                data1: note,
                data2: pressure,
                value16: 0,
                flags: 0,
                tuning_cents: 0.0,
                note_id: -1,
            },
        }
    }

    /// Encode a key-based tuned note-on event at `sample_offset`.
    pub fn tuned_note_on(
        channel: MidiChannel,
        note: u8,
        velocity: u8,
        tuning_cents: f32,
        sample_offset: i32,
    ) -> Self {
        Self {
            sample_offset,
            bus_index: 0,
            kind: MIDI_KIND_TUNED_NOTE_ON,
            channel: channel.as_index(),
            data1: note,
            data2: velocity,
            value16: 0,
            flags: 0,
            tuning_cents,
            note_id: -1,
        }
    }

    /// Decode back into a [`MidiEvent`] when this record represents a standard MIDI event.
    pub fn to_midi_event(&self) -> Option<MidiEvent> {
        let channel = MidiChannel::from_index(self.channel)?;
        match self.kind {
            MIDI_KIND_NOTE_ON | MIDI_KIND_TUNED_NOTE_ON => Some(MidiEvent::NoteOn {
                channel,
                note: self.data1,
                velocity: self.data2,
            }),
            MIDI_KIND_NOTE_OFF => Some(MidiEvent::NoteOff {
                channel,
                note: self.data1,
                velocity: self.data2,
            }),
            MIDI_KIND_CONTROL_CHANGE => Some(MidiEvent::ControlChange {
                channel,
                controller: self.data1,
                value: self.data2,
            }),
            MIDI_KIND_PROGRAM_CHANGE => Some(MidiEvent::ProgramChange {
                channel,
                program: self.data1,
            }),
            MIDI_KIND_PITCH_BEND => Some(MidiEvent::PitchBend {
                channel,
                value: self.value16,
            }),
            MIDI_KIND_CHANNEL_AFTERTOUCH => Some(MidiEvent::ChannelAftertouch {
                channel,
                pressure: self.data1,
            }),
            MIDI_KIND_POLY_AFTERTOUCH => Some(MidiEvent::PolyAftertouch {
                channel,
                note: self.data1,
                pressure: self.data2,
            }),
            _ => None,
        }
    }

    /// Returns `true` if this event is a tuned note-on carrying explicit `tuning_cents`.
    pub const fn is_tuned_note_on(&self) -> bool {
        self.kind == MIDI_KIND_TUNED_NOTE_ON
    }

    /// Encode a non-pointer-backed output [`PluginEvent`] into a fixed-size record without
    /// heap allocation. Returns `None` for variable-length pointer-backed events (e.g. SysEx).
    pub fn from_plugin_event(event: &PluginEvent) -> Option<Self> {
        match event.data {
            PluginEventData::NoteOn {
                channel,
                pitch,
                tuning,
                velocity,
                length: _,
                note_id,
            } => Some(Self {
                sample_offset: event.sample_offset,
                bus_index: event.bus_index,
                kind: MIDI_KIND_PLUGIN_NOTE_ON,
                channel: channel.clamp(0, 15) as u8,
                data1: pitch.clamp(0, 127) as u8,
                data2: (velocity.clamp(0.0, 1.0) * 127.0).round() as u8,
                value16: event.flags,
                flags: 0,
                tuning_cents: tuning,
                note_id,
            }),
            PluginEventData::NoteOff {
                channel,
                pitch,
                velocity,
                note_id,
                tuning,
            } => Some(Self {
                sample_offset: event.sample_offset,
                bus_index: event.bus_index,
                kind: MIDI_KIND_PLUGIN_NOTE_OFF,
                channel: channel.clamp(0, 15) as u8,
                data1: pitch.clamp(0, 127) as u8,
                data2: (velocity.clamp(0.0, 1.0) * 127.0).round() as u8,
                value16: event.flags,
                flags: 0,
                tuning_cents: tuning,
                note_id,
            }),
            PluginEventData::PolyPressure {
                channel,
                pitch,
                pressure,
                note_id,
            } => Some(Self {
                sample_offset: event.sample_offset,
                bus_index: event.bus_index,
                kind: MIDI_KIND_PLUGIN_POLY_PRESSURE,
                channel: channel.clamp(0, 15) as u8,
                data1: pitch.clamp(0, 127) as u8,
                data2: (pressure.clamp(0.0, 1.0) * 127.0).round() as u8,
                value16: event.flags,
                flags: 0,
                tuning_cents: pressure,
                note_id,
            }),
            PluginEventData::LegacyMidiCcOut {
                control_number,
                channel,
                value,
                value2,
            } => Some(Self {
                sample_offset: event.sample_offset,
                bus_index: event.bus_index,
                kind: MIDI_KIND_PLUGIN_LEGACY_CC_OUT,
                channel: channel.clamp(0, 15) as u8,
                data1: control_number,
                data2: value,
                value16: u16::from(value2),
                flags: event.flags,
                tuning_cents: 0.0,
                note_id: -1,
            }),
            _ => None,
        }
    }

    /// Convert back into an inline (non-allocating) [`PluginEvent`].
    pub fn to_plugin_event(&self) -> Option<PluginEvent> {
        let data = match self.kind {
            MIDI_KIND_PLUGIN_NOTE_ON => PluginEventData::NoteOn {
                channel: i16::from(self.channel),
                pitch: i16::from(self.data1),
                tuning: self.tuning_cents,
                velocity: f32::from(self.data2) / 127.0,
                length: 0,
                note_id: self.note_id,
            },
            MIDI_KIND_PLUGIN_NOTE_OFF => PluginEventData::NoteOff {
                channel: i16::from(self.channel),
                pitch: i16::from(self.data1),
                velocity: f32::from(self.data2) / 127.0,
                note_id: self.note_id,
                tuning: self.tuning_cents,
            },
            MIDI_KIND_PLUGIN_POLY_PRESSURE => PluginEventData::PolyPressure {
                channel: i16::from(self.channel),
                pitch: i16::from(self.data1),
                pressure: self.tuning_cents,
                note_id: self.note_id,
            },
            MIDI_KIND_PLUGIN_LEGACY_CC_OUT => PluginEventData::LegacyMidiCcOut {
                control_number: self.data1,
                channel: self.channel as i8,
                value: self.data2,
                value2: self.value16 as u8,
            },
            _ => {
                let midi = self.to_midi_event()?;
                let mut ev = PluginEvent::from(midi);
                ev.sample_offset = self.sample_offset;
                ev.bus_index = self.bus_index;
                return Some(ev);
            }
        };
        Some(PluginEvent {
            bus_index: self.bus_index,
            sample_offset: self.sample_offset,
            ppq_position: 0.0,
            flags: if self.kind == MIDI_KIND_PLUGIN_LEGACY_CC_OUT {
                self.flags
            } else {
                self.value16
            },
            data,
        })
    }
}

/// Fixed-size sample-accurate parameter change record stored in shared memory.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SharedParamChange {
    /// VST3 parameter identifier.
    pub id: u32,
    /// Sample offset within the audio block.
    pub sample_offset: i32,
    /// Normalized parameter value (`0.0..=1.0`).
    pub value: f64,
}

/// Summary returned after one successful shared-memory audio block exchange.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RealtimeBlockReport {
    /// Number of output MIDI events written into the caller's output slice.
    pub output_midi_count: usize,
    /// Number of output parameter changes written into the caller's output slice.
    pub output_param_count: usize,
    /// Number of output MIDI events dropped because the fixed SHM slot capacity was full.
    pub dropped_output_midi: u32,
    /// Number of output parameter changes dropped because the fixed SHM slot capacity was full.
    pub dropped_output_params: u32,
}

#[repr(C, align(64))]
struct SharedHeader {
    magic: [u8; 8],
    version: u32,
    header_size: u32,
    total_bytes: u64,

    // Negotiated limits (immutable after creation).
    max_input_buses: u32,
    max_output_buses: u32,
    max_input_channels: u32,
    max_output_channels: u32,
    max_frames: u32,
    max_input_midi: u32,
    max_output_midi: u32,
    max_input_params: u32,
    max_output_params: u32,
    _pad0: u32,

    // Immutable byte offsets verified on peer attach.
    input_bus_desc_offset: u64,
    output_bus_desc_offset: u64,
    input_audio_offset: u64,
    output_audio_offset: u64,
    input_midi_offset: u64,
    output_midi_offset: u64,
    input_param_offset: u64,
    output_param_offset: u64,

    // Separate hot cross-core handshake state from immutable config and split host-written
    // request metadata from helper-written response metadata onto distinct 64-byte cache lines
    // to prevent false sharing during spin/poll loops.
    _pad_state_line: [u8; 64],
    state: AtomicU32,
    helper_attached: AtomicU32,
    shutdown_requested: AtomicU32,
    _pad_req_line: [u8; 52],

    // Host-written per-block request metadata (own 64-byte cache line).
    generation: AtomicU64,
    request_seq: AtomicU64,
    req_sample_rate_bits: AtomicU64,
    req_flags: AtomicU32,
    req_mode: AtomicU32,
    req_frames: AtomicU32,
    req_input_buses: AtomicU32,
    req_output_buses: AtomicU32,
    req_input_channels: AtomicU32,
    req_output_channels: AtomicU32,
    req_input_midi_count: AtomicU32,
    req_input_param_count: AtomicU32,
    _pad_resp_line: [u8; 64],

    // Helper-written per-block response metadata (own 64-byte cache line).
    response_seq: AtomicU64,
    response_generation: AtomicU64,
    response_status: AtomicU32,
    response_code: AtomicI32,
    resp_output_buses: AtomicU32,
    resp_output_channels: AtomicU32,
    resp_output_midi_count: AtomicU32,
    resp_output_param_count: AtomicU32,
    resp_dropped_output_midi: AtomicU32,
    resp_dropped_output_params: AtomicU32,
}

// ============================================================================
// Platform shared-memory mapping backend (Unix mmap / Windows file mapping)
// ============================================================================

#[cfg(unix)]
mod platform {
    use super::{RealtimeIpcError, RealtimeTransportDescriptor, MAX_RT_MAPPING_BYTES};
    use std::fs::OpenOptions;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    pub(super) struct SharedMapping {
        ptr: *mut u8,
        len: usize,
        unlink_path: Option<PathBuf>,
    }

    // SAFETY: `ptr` points to a process-lifetime `MAP_SHARED` mapping owned exclusively by this
    // `SharedMapping` handle and accessed through atomic synchronization in `SharedHeader`.
    unsafe impl Send for SharedMapping {}
    unsafe impl Sync for SharedMapping {}

    impl SharedMapping {
        pub(super) fn create(
            total_bytes: usize,
        ) -> Result<(Self, RealtimeTransportDescriptor), RealtimeIpcError> {
            static COUNTER: AtomicU64 = AtomicU64::new(1);
            let pid = std::process::id();
            let mut last_err = None;
            let mut created = None;

            for _ in 0..32 {
                let id = COUNTER.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir().join(format!("vst3_rt_{pid}_{id}.shm"));
                match OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&path)
                {
                    Ok(file) => {
                        created = Some((path, file));
                        break;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                        last_err = Some(err);
                    }
                    Err(err) => return Err(RealtimeIpcError::Io(err)),
                }
            }

            let (path, file) = created.ok_or_else(|| {
                RealtimeIpcError::Io(last_err.unwrap_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        "failed to allocate unique shared-memory path",
                    )
                }))
            })?;

            if let Err(err) = file.set_len(total_bytes as u64) {
                let _ = std::fs::remove_file(&path);
                return Err(RealtimeIpcError::Io(err));
            }

            // SAFETY: `file` is a valid read/write fd sized to `total_bytes > 0`; `MAP_SHARED`
            // maps a fresh page-aligned region owned by this mapping until `munmap` in `Drop`.
            let raw = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    total_bytes,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    file.as_raw_fd(),
                    0,
                )
            };
            if raw == libc::MAP_FAILED {
                let err = std::io::Error::last_os_error();
                let _ = std::fs::remove_file(&path);
                return Err(RealtimeIpcError::Io(err));
            }

            let ptr = raw.cast::<u8>();
            // SAFETY: `ptr` is valid for `total_bytes` writable bytes and no peer has opened the
            // region yet.
            unsafe {
                std::ptr::write_bytes(ptr, 0, total_bytes);
            }

            let descriptor = RealtimeTransportDescriptor {
                mapping_name: path.to_string_lossy().into_owned(),
                request_event_name: None,
                response_event_name: None,
                total_bytes: total_bytes as u64,
            };
            Ok((
                Self {
                    ptr,
                    len: total_bytes,
                    unlink_path: Some(path),
                },
                descriptor,
            ))
        }

        pub(super) fn open(
            descriptor: &RealtimeTransportDescriptor,
        ) -> Result<Self, RealtimeIpcError> {
            let total_bytes = usize::try_from(descriptor.total_bytes).map_err(|_| {
                RealtimeIpcError::InvalidLayout {
                    reason: "mapping size exceeds platform usize",
                }
            })?;
            if total_bytes == 0 || total_bytes > MAX_RT_MAPPING_BYTES {
                return Err(RealtimeIpcError::BoundsExceeded {
                    field: "total_bytes",
                    requested: total_bytes,
                    max: MAX_RT_MAPPING_BYTES,
                });
            }

            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&descriptor.mapping_name)?;
            let actual_len = file.metadata()?.len();
            if actual_len != descriptor.total_bytes {
                return Err(RealtimeIpcError::InvalidLayout {
                    reason: "shared-memory backing file length mismatch",
                });
            }

            // SAFETY: `file` is open read/write and its length matches `total_bytes > 0`.
            let raw = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    total_bytes,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    file.as_raw_fd(),
                    0,
                )
            };
            if raw == libc::MAP_FAILED {
                return Err(RealtimeIpcError::Io(std::io::Error::last_os_error()));
            }

            Ok(Self {
                ptr: raw.cast::<u8>(),
                len: total_bytes,
                unlink_path: None,
            })
        }

        pub(super) fn as_ptr(&self) -> *mut u8 {
            self.ptr
        }

        pub(super) fn len(&self) -> usize {
            self.len
        }

        pub(super) fn signal_request(&self) {}

        pub(super) fn signal_response(&self) {}

        pub(super) fn wait_for_response_step(&self, remaining: Duration) {
            let sleep_us = remaining.as_micros().min(100) as u64;
            if sleep_us > 0 {
                std::thread::sleep(Duration::from_micros(sleep_us));
            } else {
                std::thread::yield_now();
            }
        }

        pub(super) fn wait_for_request_step(&self, idle_iters: u32) {
            if idle_iters < 64 {
                std::hint::spin_loop();
            } else if idle_iters < 128 {
                std::thread::yield_now();
            } else {
                std::thread::sleep(Duration::from_micros(200));
            }
        }
    }

    impl Drop for SharedMapping {
        fn drop(&mut self) {
            // SAFETY: `self.ptr` was returned by `libc::mmap` with length `self.len`.
            unsafe {
                let _ = libc::munmap(self.ptr.cast(), self.len);
            }
            if let Some(ref path) = self.unlink_path {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

#[cfg(windows)]
mod platform {
    use super::{RealtimeIpcError, RealtimeTransportDescriptor, MAX_RT_MAPPING_BYTES};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;
    use winapi::shared::minwindef::DWORD;
    use winapi::um::handleapi::{CloseHandle, INVALID_HANDLE_VALUE};
    use winapi::um::memoryapi::{
        CreateFileMappingW, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_ALL_ACCESS,
    };
    use winapi::um::synchapi::{CreateEventW, OpenEventW, SetEvent, WaitForSingleObject};
    use winapi::um::winnt::{EVENT_MODIFY_STATE, HANDLE, PAGE_READWRITE, SYNCHRONIZE};

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub(super) struct SharedMapping {
        ptr: *mut u8,
        len: usize,
        mapping_handle: HANDLE,
        request_event: HANDLE,
        response_event: HANDLE,
    }

    // SAFETY: Win32 mapping views and event handles are valid across threads until closed in Drop.
    unsafe impl Send for SharedMapping {}
    unsafe impl Sync for SharedMapping {}

    impl SharedMapping {
        pub(super) fn create(
            total_bytes: usize,
        ) -> Result<(Self, RealtimeTransportDescriptor), RealtimeIpcError> {
            static COUNTER: AtomicU64 = AtomicU64::new(1);
            let pid = std::process::id();
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let mapping_name = format!("Local\\vst3_rt_map_{pid}_{id}");
            let req_name = format!("Local\\vst3_rt_req_{pid}_{id}");
            let resp_name = format!("Local\\vst3_rt_resp_{pid}_{id}");

            let wide_map = to_wide_null(&mapping_name);
            let wide_req = to_wide_null(&req_name);
            let wide_resp = to_wide_null(&resp_name);

            let size_u64 = total_bytes as u64;
            let size_hi = (size_u64 >> 32) as DWORD;
            let size_lo = (size_u64 & 0xFFFF_FFFF) as DWORD;

            // SAFETY: Win32 pagefile-backed named mapping + auto-reset events with valid NUL-terminated UTF-16 names.
            unsafe {
                let mapping_handle = CreateFileMappingW(
                    INVALID_HANDLE_VALUE,
                    std::ptr::null_mut(),
                    PAGE_READWRITE,
                    size_hi,
                    size_lo,
                    wide_map.as_ptr(),
                );
                if mapping_handle.is_null() {
                    return Err(RealtimeIpcError::Io(std::io::Error::last_os_error()));
                }

                let view = MapViewOfFile(mapping_handle, FILE_MAP_ALL_ACCESS, 0, 0, total_bytes);
                if view.is_null() {
                    let err = std::io::Error::last_os_error();
                    CloseHandle(mapping_handle);
                    return Err(RealtimeIpcError::Io(err));
                }

                let request_event = CreateEventW(std::ptr::null_mut(), 0, 0, wide_req.as_ptr());
                if request_event.is_null() {
                    let err = std::io::Error::last_os_error();
                    UnmapViewOfFile(view);
                    CloseHandle(mapping_handle);
                    return Err(RealtimeIpcError::Io(err));
                }

                let response_event = CreateEventW(std::ptr::null_mut(), 0, 0, wide_resp.as_ptr());
                if response_event.is_null() {
                    let err = std::io::Error::last_os_error();
                    CloseHandle(request_event);
                    UnmapViewOfFile(view);
                    CloseHandle(mapping_handle);
                    return Err(RealtimeIpcError::Io(err));
                }

                let ptr = view.cast::<u8>();
                std::ptr::write_bytes(ptr, 0, total_bytes);

                let descriptor = RealtimeTransportDescriptor {
                    mapping_name,
                    request_event_name: Some(req_name),
                    response_event_name: Some(resp_name),
                    total_bytes: total_bytes as u64,
                };

                Ok((
                    Self {
                        ptr,
                        len: total_bytes,
                        mapping_handle,
                        request_event,
                        response_event,
                    },
                    descriptor,
                ))
            }
        }

        pub(super) fn open(
            descriptor: &RealtimeTransportDescriptor,
        ) -> Result<Self, RealtimeIpcError> {
            let total_bytes = usize::try_from(descriptor.total_bytes).map_err(|_| {
                RealtimeIpcError::InvalidLayout {
                    reason: "mapping size exceeds platform usize",
                }
            })?;
            if total_bytes == 0 || total_bytes > MAX_RT_MAPPING_BYTES {
                return Err(RealtimeIpcError::BoundsExceeded {
                    field: "total_bytes",
                    requested: total_bytes,
                    max: MAX_RT_MAPPING_BYTES,
                });
            }

            let req_name = descriptor.request_event_name.as_deref().ok_or(
                RealtimeIpcError::InvalidLayout {
                    reason: "missing request event name",
                },
            )?;
            let resp_name = descriptor.response_event_name.as_deref().ok_or(
                RealtimeIpcError::InvalidLayout {
                    reason: "missing response event name",
                },
            )?;

            let wide_map = to_wide_null(&descriptor.mapping_name);
            let wide_req = to_wide_null(req_name);
            let wide_resp = to_wide_null(resp_name);

            // SAFETY: Win32 handles opened with exact access rights and cleaned up on any failure.
            unsafe {
                let mapping_handle = OpenFileMappingW(FILE_MAP_ALL_ACCESS, 0, wide_map.as_ptr());
                if mapping_handle.is_null() {
                    return Err(RealtimeIpcError::Io(std::io::Error::last_os_error()));
                }

                let view = MapViewOfFile(mapping_handle, FILE_MAP_ALL_ACCESS, 0, 0, total_bytes);
                if view.is_null() {
                    let err = std::io::Error::last_os_error();
                    CloseHandle(mapping_handle);
                    return Err(RealtimeIpcError::Io(err));
                }

                let request_event =
                    OpenEventW(EVENT_MODIFY_STATE | SYNCHRONIZE, 0, wide_req.as_ptr());
                if request_event.is_null() {
                    let err = std::io::Error::last_os_error();
                    UnmapViewOfFile(view);
                    CloseHandle(mapping_handle);
                    return Err(RealtimeIpcError::Io(err));
                }

                let response_event =
                    OpenEventW(EVENT_MODIFY_STATE | SYNCHRONIZE, 0, wide_resp.as_ptr());
                if response_event.is_null() {
                    let err = std::io::Error::last_os_error();
                    CloseHandle(request_event);
                    UnmapViewOfFile(view);
                    CloseHandle(mapping_handle);
                    return Err(RealtimeIpcError::Io(err));
                }

                Ok(Self {
                    ptr: view.cast::<u8>(),
                    len: total_bytes,
                    mapping_handle,
                    request_event,
                    response_event,
                })
            }
        }

        pub(super) fn as_ptr(&self) -> *mut u8 {
            self.ptr
        }

        pub(super) fn len(&self) -> usize {
            self.len
        }

        pub(super) fn signal_request(&self) {
            // SAFETY: `request_event` is a valid Win32 event handle owned by `self`.
            unsafe {
                let _ = SetEvent(self.request_event);
            }
        }

        pub(super) fn signal_response(&self) {
            // SAFETY: `response_event` is a valid Win32 event handle owned by `self`.
            unsafe {
                let _ = SetEvent(self.response_event);
            }
        }

        pub(super) fn wait_for_response_step(&self, remaining: Duration) {
            let ms = remaining.as_millis().clamp(1, 5) as DWORD;
            // SAFETY: `response_event` is a valid Win32 event handle owned by `self`.
            unsafe {
                let _ = WaitForSingleObject(self.response_event, ms);
            }
        }

        pub(super) fn wait_for_request_step(&self, idle_iters: u32) {
            if idle_iters < 32 {
                std::hint::spin_loop();
            } else {
                // SAFETY: `request_event` is a valid Win32 event handle owned by `self`.
                unsafe {
                    let _ = WaitForSingleObject(self.request_event, 2);
                }
            }
        }
    }

    impl Drop for SharedMapping {
        fn drop(&mut self) {
            // SAFETY: every handle and view was successfully created/opened in `create`/`open`.
            unsafe {
                let _ = UnmapViewOfFile(self.ptr.cast());
                let _ = CloseHandle(self.request_event);
                let _ = CloseHandle(self.response_event);
                let _ = CloseHandle(self.mapping_handle);
            }
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod platform {
    use super::{RealtimeIpcError, RealtimeTransportDescriptor};
    use std::time::Duration;

    pub(super) struct SharedMapping;

    impl SharedMapping {
        pub(super) fn create(
            _total_bytes: usize,
        ) -> Result<(Self, RealtimeTransportDescriptor), RealtimeIpcError> {
            Err(RealtimeIpcError::UnsupportedPlatform)
        }

        pub(super) fn open(
            _descriptor: &RealtimeTransportDescriptor,
        ) -> Result<Self, RealtimeIpcError> {
            Err(RealtimeIpcError::UnsupportedPlatform)
        }

        pub(super) fn as_ptr(&self) -> *mut u8 {
            std::ptr::null_mut()
        }

        pub(super) fn len(&self) -> usize {
            0
        }

        pub(super) fn signal_request(&self) {}
        pub(super) fn signal_response(&self) {}
        pub(super) fn wait_for_response_step(&self, _remaining: Duration) {}
        pub(super) fn wait_for_request_step(&self, _idle_iters: u32) {}
    }
}

use platform::SharedMapping;

// ============================================================================
// Header & section pointer helpers
// ============================================================================

fn header_ref(mapping: &SharedMapping) -> &SharedHeader {
    debug_assert!(mapping.len() >= std::mem::size_of::<SharedHeader>());
    debug_assert_eq!(
        (mapping.as_ptr() as usize) % std::mem::align_of::<SharedHeader>(),
        0
    );
    // SAFETY: `SharedMapping` is page-aligned (`>= 64`-byte alignment) and sized to at least
    // `RealtimeLayout::total_bytes >= size_of::<SharedHeader>()`. Mutable fields inside
    // `SharedHeader` use atomics exclusively.
    unsafe { &*mapping.as_ptr().cast::<SharedHeader>() }
}

/// Write immutable header metadata immediately after creating the mapping, before any peer maps it.
fn init_header(mapping: &SharedMapping, layout: &RealtimeLayout, generation: u64) {
    let ptr = mapping.as_ptr().cast::<SharedHeader>();
    // SAFETY: exclusive creator initialization before publishing the descriptor to any peer.
    unsafe {
        (*ptr).magic = REALTIME_IPC_MAGIC;
        (*ptr).version = REALTIME_IPC_VERSION;
        (*ptr).header_size = std::mem::size_of::<SharedHeader>() as u32;
        (*ptr).total_bytes = layout.total_bytes as u64;
        (*ptr).max_input_buses = layout.config.max_input_buses;
        (*ptr).max_output_buses = layout.config.max_output_buses;
        (*ptr).max_input_channels = layout.config.max_input_channels;
        (*ptr).max_output_channels = layout.config.max_output_channels;
        (*ptr).max_frames = layout.config.max_frames;
        (*ptr).max_input_midi = layout.config.max_input_midi;
        (*ptr).max_output_midi = layout.config.max_output_midi;
        (*ptr).max_input_params = layout.config.max_input_params;
        (*ptr).max_output_params = layout.config.max_output_params;
        (*ptr)._pad0 = 0;
        (*ptr).input_bus_desc_offset = layout.input_bus_desc_offset as u64;
        (*ptr).output_bus_desc_offset = layout.output_bus_desc_offset as u64;
        (*ptr).input_audio_offset = layout.input_audio_offset as u64;
        (*ptr).output_audio_offset = layout.output_audio_offset as u64;
        (*ptr).input_midi_offset = layout.input_midi_offset as u64;
        (*ptr).output_midi_offset = layout.output_midi_offset as u64;
        (*ptr).input_param_offset = layout.input_param_offset as u64;
        (*ptr).output_param_offset = layout.output_param_offset as u64;
    }
    let header = header_ref(mapping);
    header.generation.store(generation, Ordering::Relaxed);
    header.request_seq.store(0, Ordering::Relaxed);
    header.response_seq.store(0, Ordering::Relaxed);
    header.response_generation.store(0, Ordering::Relaxed);
    header.helper_attached.store(0, Ordering::Relaxed);
    header.shutdown_requested.store(0, Ordering::Relaxed);
    header.state.store(STATE_IDLE, Ordering::Release);
}

/// Validate that a mapped region's header matches `expected_layout` and `expected_generation`.
fn validate_header(
    mapping: &SharedMapping,
    expected_layout: &RealtimeLayout,
    expected_generation: u64,
) -> Result<(), RealtimeIpcError> {
    if mapping.len() < std::mem::size_of::<SharedHeader>()
        || mapping.len() != expected_layout.total_bytes
    {
        return Err(RealtimeIpcError::InvalidLayout {
            reason: "mapping length does not match negotiated layout",
        });
    }
    let header = header_ref(mapping);
    if header.magic != REALTIME_IPC_MAGIC {
        return Err(RealtimeIpcError::InvalidLayout {
            reason: "shared-memory magic mismatch",
        });
    }
    if header.version != REALTIME_IPC_VERSION {
        return Err(RealtimeIpcError::InvalidLayout {
            reason: "shared-memory layout version mismatch",
        });
    }
    if header.header_size as usize != std::mem::size_of::<SharedHeader>() {
        return Err(RealtimeIpcError::InvalidLayout {
            reason: "shared-memory header size mismatch",
        });
    }
    if header.total_bytes as usize != expected_layout.total_bytes {
        return Err(RealtimeIpcError::InvalidLayout {
            reason: "shared-memory total_bytes mismatch",
        });
    }
    let cfg = expected_layout.config;
    if header.max_input_buses != cfg.max_input_buses
        || header.max_output_buses != cfg.max_output_buses
        || header.max_input_channels != cfg.max_input_channels
        || header.max_output_channels != cfg.max_output_channels
        || header.max_frames != cfg.max_frames
        || header.max_input_midi != cfg.max_input_midi
        || header.max_output_midi != cfg.max_output_midi
        || header.max_input_params != cfg.max_input_params
        || header.max_output_params != cfg.max_output_params
        || header.input_bus_desc_offset as usize != expected_layout.input_bus_desc_offset
        || header.output_bus_desc_offset as usize != expected_layout.output_bus_desc_offset
        || header.input_audio_offset as usize != expected_layout.input_audio_offset
        || header.output_audio_offset as usize != expected_layout.output_audio_offset
        || header.input_midi_offset as usize != expected_layout.input_midi_offset
        || header.output_midi_offset as usize != expected_layout.output_midi_offset
        || header.input_param_offset as usize != expected_layout.input_param_offset
        || header.output_param_offset as usize != expected_layout.output_param_offset
    {
        return Err(RealtimeIpcError::InvalidLayout {
            reason: "shared-memory header dimensions or offsets mismatch",
        });
    }
    let actual_gen = header.generation.load(Ordering::Acquire);
    if actual_gen != expected_generation {
        return Err(RealtimeIpcError::StaleGeneration {
            expected: expected_generation,
            actual: actual_gen,
        });
    }
    Ok(())
}

/// Write `src` into the mapped region at `base_offset + index * size_of::<T>()`.
///
/// # Safety
/// Caller must hold exclusive protocol phase ownership of this region and ensure
/// `base_offset + (index + 1) * size_of::<T>() <= mapping.len()`.
unsafe fn write_elem<T: Copy>(mapping: &SharedMapping, base_offset: usize, index: usize, value: T) {
    let byte_offset = base_offset + index * std::mem::size_of::<T>();
    debug_assert!(byte_offset + std::mem::size_of::<T>() <= mapping.len());
    let dst = mapping.as_ptr().add(byte_offset).cast::<T>();
    std::ptr::write(dst, value);
}

/// Read one `T` from the mapped region at `base_offset + index * size_of::<T>()`.
///
/// # Safety
/// Caller must hold protocol phase ownership of this region and ensure
/// `base_offset + (index + 1) * size_of::<T>() <= mapping.len()`.
unsafe fn read_elem<T: Copy>(mapping: &SharedMapping, base_offset: usize, index: usize) -> T {
    let byte_offset = base_offset + index * std::mem::size_of::<T>();
    debug_assert!(byte_offset + std::mem::size_of::<T>() <= mapping.len());
    let src = mapping.as_ptr().add(byte_offset).cast::<T>();
    std::ptr::read(src)
}

/// Copy `count` `f32` samples from `src` into channel `channel_index` of an audio section.
///
/// # Safety
/// Caller must hold exclusive protocol phase ownership and ensure `channel_index < max_channels`
/// and `count <= max_frames`.
unsafe fn write_audio_channel(
    mapping: &SharedMapping,
    base_offset: usize,
    max_frames: usize,
    channel_index: usize,
    src: &[f32],
    frames: usize,
) {
    let byte_offset = base_offset + channel_index * max_frames * std::mem::size_of::<f32>();
    debug_assert!(byte_offset + frames * std::mem::size_of::<f32>() <= mapping.len());
    let dst = mapping.as_ptr().add(byte_offset).cast::<f32>();
    let copy_len = src.len().min(frames);
    if copy_len > 0 {
        std::ptr::copy_nonoverlapping(src.as_ptr(), dst, copy_len);
    }
    if copy_len < frames {
        std::ptr::write_bytes(dst.add(copy_len), 0, frames - copy_len);
    }
}

/// Copy `frames` `f32` samples from channel `channel_index` of an audio section into `dst`.
///
/// # Safety
/// Caller must hold protocol phase ownership and ensure `channel_index < max_channels` and
/// `frames <= max_frames`.
unsafe fn read_audio_channel(
    mapping: &SharedMapping,
    base_offset: usize,
    max_frames: usize,
    channel_index: usize,
    dst: &mut [f32],
    frames: usize,
) {
    let byte_offset = base_offset + channel_index * max_frames * std::mem::size_of::<f32>();
    debug_assert!(byte_offset + frames * std::mem::size_of::<f32>() <= mapping.len());
    let src = mapping.as_ptr().add(byte_offset).cast::<f32>();
    let copy_len = dst.len().min(frames);
    if copy_len > 0 {
        std::ptr::copy_nonoverlapping(src, dst.as_mut_ptr(), copy_len);
    }
    if copy_len < dst.len() {
        dst[copy_len..].fill(0.0);
    }
}

// ============================================================================
// Host-side client (`RealtimeAudioHost`)
// ============================================================================

/// Host-side client for the bounded shared-memory realtime audio transport.
///
/// Created on the control plane when attaching to a helper process and driven on the audio
/// callback thread with zero heap allocations.
pub struct RealtimeAudioHost {
    mapping: SharedMapping,
    layout: RealtimeLayout,
    descriptor: RealtimeTransportDescriptor,
    generation: u64,
    next_seq: u64,
    deadline: Duration,
    faulted: bool,
    helper_eof: Option<Arc<AtomicBool>>,
}

impl RealtimeAudioHost {
    /// Allocate and initialize a new bounded shared-memory region for `config` and `generation`.
    pub fn create(
        config: RealtimeTransportConfig,
        generation: u64,
        deadline: Duration,
    ) -> Result<Self, RealtimeIpcError> {
        let layout = config.validate()?;
        let (mapping, descriptor) = SharedMapping::create(layout.total_bytes)?;
        init_header(&mapping, &layout, generation);
        Ok(Self {
            mapping,
            layout,
            descriptor,
            generation,
            next_seq: 1,
            deadline,
            faulted: false,
            helper_eof: None,
        })
    }

    /// Bind a lock-free helper stdout EOF indicator (`true` once the helper's stdout closes) so
    /// an in-flight audio block detects a helper crash immediately without waiting for the full
    /// deadline.
    pub fn set_helper_eof_flag(&mut self, helper_eof: Arc<AtomicBool>) {
        self.helper_eof = Some(helper_eof);
    }

    /// Return the descriptor to send to the helper over the control pipe.
    pub fn descriptor(&self) -> &RealtimeTransportDescriptor {
        &self.descriptor
    }

    /// Return the validated layout for this mapping.
    pub fn layout(&self) -> &RealtimeLayout {
        &self.layout
    }

    /// Return the helper generation bound to this mapping.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Return the configured per-block deadline.
    pub fn deadline(&self) -> Duration {
        self.deadline
    }

    /// Returns `true` if this transport has suffered a fatal fault (timeout, crash, or stale
    /// generation/sequence) and requires recovery before further use.
    pub fn is_faulted(&self) -> bool {
        self.faulted
    }

    /// Returns `true` if the helper has attached to the shared mapping and has not closed it.
    pub fn is_helper_attached(&self) -> bool {
        let header = header_ref(&self.mapping);
        header.helper_attached.load(Ordering::Acquire) != 0
            && header.state.load(Ordering::Acquire) != STATE_CLOSED
    }

    /// Signal the helper's realtime audio worker to detach and stop cleanly.
    pub fn close(&mut self) {
        let header = header_ref(&self.mapping);
        header.shutdown_requested.store(1, Ordering::Release);
        header.state.store(STATE_CLOSED, Ordering::Release);
        self.mapping.signal_request();
        self.faulted = true;
    }

    /// Process a flat [`AudioBuffers`] block over shared memory with zero heap allocations.
    pub fn process_audio_buffers(
        &mut self,
        buffers: &mut AudioBuffers,
        midi_in: &[SharedMidiEvent],
        params_in: &[SharedParamChange],
        midi_out: &mut [SharedMidiEvent],
        params_out: &mut [SharedParamChange],
        flags: u32,
    ) -> Result<RealtimeBlockReport, RealtimeIpcError> {
        let frames = buffers
            .outputs
            .first()
            .map(Vec::len)
            .unwrap_or(buffers.block_size);
        let input_channels = buffers.inputs.len();
        let output_channels = buffers.outputs.len();
        let cfg = self.layout.config;

        self.check_ready()?;
        check_max("frames", frames, cfg.max_frames as usize)?;
        check_max(
            "input_channels",
            input_channels,
            cfg.max_input_channels as usize,
        )?;
        check_max(
            "output_channels",
            output_channels,
            cfg.max_output_channels as usize,
        )?;
        check_max("input_midi", midi_in.len(), cfg.max_input_midi as usize)?;
        check_max(
            "input_params",
            params_in.len(),
            cfg.max_input_params as usize,
        )?;

        let max_frames = cfg.max_frames as usize;
        // SAFETY: `check_ready()` confirmed `STATE_IDLE`, so the host owns the payload buffers
        // exclusively until `state = STATE_REQUEST_PENDING` is published below.
        unsafe {
            for (ch, src) in buffers.inputs.iter().enumerate() {
                write_audio_channel(
                    &self.mapping,
                    self.layout.input_audio_offset,
                    max_frames,
                    ch,
                    src,
                    frames,
                );
            }
            for (idx, &ev) in midi_in.iter().enumerate() {
                write_elem(&self.mapping, self.layout.input_midi_offset, idx, ev);
            }
            for (idx, &param) in params_in.iter().enumerate() {
                write_elem(&self.mapping, self.layout.input_param_offset, idx, param);
            }
        }

        let seq = self.publish_request(
            RT_MODE_FLAT,
            frames as u32,
            u32::from(input_channels > 0),
            u32::from(output_channels > 0),
            input_channels as u32,
            output_channels as u32,
            midi_in.len() as u32,
            params_in.len() as u32,
            buffers.sample_rate,
            flags,
        );

        let report =
            self.wait_and_read_response(seq, midi_out, params_out, |mapping, layout, resp_ch| {
                let max_frames = layout.config.max_frames as usize;
                let available = (resp_ch as usize).min(layout.config.max_output_channels as usize);
                for (ch, dst) in buffers.outputs.iter_mut().enumerate() {
                    if ch < available {
                        // SAFETY: host owns response region during `STATE_RESPONSE_READY` before
                        // resetting to `STATE_IDLE`, and `ch < available <= max_output_channels`.
                        unsafe {
                            read_audio_channel(
                                mapping,
                                layout.output_audio_offset,
                                max_frames,
                                ch,
                                dst,
                                frames,
                            );
                        }
                    } else {
                        dst.fill(0.0);
                    }
                }
            })?;

        Ok(report)
    }

    /// Process a multi-bus [`BusAudioBuffers`] block over shared memory with zero heap allocations.
    pub fn process_bus_audio_buffers(
        &mut self,
        buffers: &mut BusAudioBuffers,
        midi_in: &[SharedMidiEvent],
        params_in: &[SharedParamChange],
        midi_out: &mut [SharedMidiEvent],
        params_out: &mut [SharedParamChange],
        flags: u32,
    ) -> Result<RealtimeBlockReport, RealtimeIpcError> {
        let frames = buffers
            .outputs
            .iter()
            .chain(&buffers.inputs)
            .flat_map(|bus| &bus.channels)
            .map(Vec::len)
            .next()
            .unwrap_or(buffers.block_size);
        let input_buses = buffers.inputs.len();
        let output_buses = buffers.outputs.len();
        let total_in_channels: usize = buffers.inputs.iter().map(|b| b.channels.len()).sum();
        let total_out_channels: usize = buffers.outputs.iter().map(|b| b.channels.len()).sum();
        let cfg = self.layout.config;

        self.check_ready()?;
        check_max("frames", frames, cfg.max_frames as usize)?;
        check_max("input_buses", input_buses, cfg.max_input_buses as usize)?;
        check_max("output_buses", output_buses, cfg.max_output_buses as usize)?;
        check_max(
            "input_channels",
            total_in_channels,
            cfg.max_input_channels as usize,
        )?;
        check_max(
            "output_channels",
            total_out_channels,
            cfg.max_output_channels as usize,
        )?;
        check_max("input_midi", midi_in.len(), cfg.max_input_midi as usize)?;
        check_max(
            "input_params",
            params_in.len(),
            cfg.max_input_params as usize,
        )?;

        let max_frames = cfg.max_frames as usize;
        // SAFETY: `check_ready()` verified `STATE_IDLE`; all bus/channel/frame/event counts were
        // bounds-checked above against the negotiated layout.
        unsafe {
            let mut in_ch_offset = 0usize;
            for (bus_idx, bus) in buffers.inputs.iter().enumerate() {
                write_elem(
                    &self.mapping,
                    self.layout.input_bus_desc_offset,
                    bus_idx,
                    SharedBusDesc {
                        channel_offset: in_ch_offset as u32,
                        channel_count: bus.channels.len() as u32,
                        active: u32::from(bus.active),
                        reserved: 0,
                    },
                );
                for ch_buf in &bus.channels {
                    write_audio_channel(
                        &self.mapping,
                        self.layout.input_audio_offset,
                        max_frames,
                        in_ch_offset,
                        ch_buf,
                        frames,
                    );
                    in_ch_offset += 1;
                }
            }

            let mut out_ch_offset = 0usize;
            for (bus_idx, bus) in buffers.outputs.iter().enumerate() {
                write_elem(
                    &self.mapping,
                    self.layout.output_bus_desc_offset,
                    bus_idx,
                    SharedBusDesc {
                        channel_offset: out_ch_offset as u32,
                        channel_count: bus.channels.len() as u32,
                        active: u32::from(bus.active),
                        reserved: 0,
                    },
                );
                out_ch_offset += bus.channels.len();
            }

            for (idx, &ev) in midi_in.iter().enumerate() {
                write_elem(&self.mapping, self.layout.input_midi_offset, idx, ev);
            }
            for (idx, &param) in params_in.iter().enumerate() {
                write_elem(&self.mapping, self.layout.input_param_offset, idx, param);
            }
        }

        let seq = self.publish_request(
            RT_MODE_BUSES,
            frames as u32,
            input_buses as u32,
            output_buses as u32,
            total_in_channels as u32,
            total_out_channels as u32,
            midi_in.len() as u32,
            params_in.len() as u32,
            buffers.sample_rate,
            flags,
        );

        let report =
            self.wait_and_read_response(seq, midi_out, params_out, |mapping, layout, resp_ch| {
                let max_frames = layout.config.max_frames as usize;
                let available = (resp_ch as usize).min(layout.config.max_output_channels as usize);
                let mut ch_idx = 0usize;
                for bus in &mut buffers.outputs {
                    for dst in &mut bus.channels {
                        if ch_idx < available {
                            // SAFETY: host owns response region during `STATE_RESPONSE_READY` and
                            // `ch_idx < available <= max_output_channels`.
                            unsafe {
                                read_audio_channel(
                                    mapping,
                                    layout.output_audio_offset,
                                    max_frames,
                                    ch_idx,
                                    dst,
                                    frames,
                                );
                            }
                        } else {
                            dst.fill(0.0);
                        }
                        ch_idx += 1;
                    }
                }
            })?;

        Ok(report)
    }

    /// Process raw per-channel audio slices with timestamped MIDI and sample-accurate parameter
    /// payloads, performing zero heap allocations on the hot path.
    #[allow(clippy::too_many_arguments)]
    pub fn process_block(
        &mut self,
        inputs: &[&[f32]],
        outputs: &mut [&mut [f32]],
        frames: usize,
        sample_rate: f64,
        midi_in: &[SharedMidiEvent],
        params_in: &[SharedParamChange],
        midi_out: &mut [SharedMidiEvent],
        params_out: &mut [SharedParamChange],
        flags: u32,
    ) -> Result<RealtimeBlockReport, RealtimeIpcError> {
        let cfg = self.layout.config;
        self.check_ready()?;
        check_max("frames", frames, cfg.max_frames as usize)?;
        check_max(
            "input_channels",
            inputs.len(),
            cfg.max_input_channels as usize,
        )?;
        check_max(
            "output_channels",
            outputs.len(),
            cfg.max_output_channels as usize,
        )?;
        check_max("input_midi", midi_in.len(), cfg.max_input_midi as usize)?;
        check_max(
            "input_params",
            params_in.len(),
            cfg.max_input_params as usize,
        )?;

        let max_frames = cfg.max_frames as usize;
        // SAFETY: `check_ready()` verified `STATE_IDLE`; all bounds were validated above.
        unsafe {
            for (ch, src) in inputs.iter().enumerate() {
                write_audio_channel(
                    &self.mapping,
                    self.layout.input_audio_offset,
                    max_frames,
                    ch,
                    src,
                    frames,
                );
            }
            for (idx, &ev) in midi_in.iter().enumerate() {
                write_elem(&self.mapping, self.layout.input_midi_offset, idx, ev);
            }
            for (idx, &param) in params_in.iter().enumerate() {
                write_elem(&self.mapping, self.layout.input_param_offset, idx, param);
            }
        }

        let seq = self.publish_request(
            RT_MODE_FLAT,
            frames as u32,
            u32::from(!inputs.is_empty()),
            u32::from(!outputs.is_empty()),
            inputs.len() as u32,
            outputs.len() as u32,
            midi_in.len() as u32,
            params_in.len() as u32,
            sample_rate,
            flags,
        );

        self.wait_and_read_response(seq, midi_out, params_out, |mapping, layout, resp_ch| {
            let max_frames = layout.config.max_frames as usize;
            let available = (resp_ch as usize).min(layout.config.max_output_channels as usize);
            for (ch, dst) in outputs.iter_mut().enumerate() {
                if ch < available {
                    // SAFETY: host owns response region during `STATE_RESPONSE_READY`.
                    unsafe {
                        read_audio_channel(
                            mapping,
                            layout.output_audio_offset,
                            max_frames,
                            ch,
                            dst,
                            frames,
                        );
                    }
                } else {
                    dst.fill(0.0);
                }
            }
        })
    }

    fn check_ready(&mut self) -> Result<(), RealtimeIpcError> {
        if self.faulted {
            return Err(RealtimeIpcError::TransportFaulted);
        }
        if self
            .helper_eof
            .as_ref()
            .is_some_and(|eof| eof.load(Ordering::Acquire))
        {
            self.faulted = true;
            return Err(RealtimeIpcError::HelperDisconnected);
        }
        let header = header_ref(&self.mapping);
        let state = header.state.load(Ordering::Acquire);
        if state == STATE_CLOSED || header.helper_attached.load(Ordering::Acquire) == 0 {
            self.faulted = true;
            return Err(RealtimeIpcError::HelperDisconnected);
        }
        if state != STATE_IDLE {
            self.faulted = true;
            return Err(RealtimeIpcError::TransportFaulted);
        }
        let gen = header.generation.load(Ordering::Acquire);
        if gen != self.generation {
            self.faulted = true;
            return Err(RealtimeIpcError::StaleGeneration {
                expected: self.generation,
                actual: gen,
            });
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn publish_request(
        &mut self,
        mode: u32,
        frames: u32,
        input_buses: u32,
        output_buses: u32,
        input_channels: u32,
        output_channels: u32,
        input_midi_count: u32,
        input_param_count: u32,
        sample_rate: f64,
        flags: u32,
    ) -> u64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1).max(1);

        let header = header_ref(&self.mapping);
        header.req_mode.store(mode, Ordering::Relaxed);
        header.req_frames.store(frames, Ordering::Relaxed);
        header.req_input_buses.store(input_buses, Ordering::Relaxed);
        header
            .req_output_buses
            .store(output_buses, Ordering::Relaxed);
        header
            .req_input_channels
            .store(input_channels, Ordering::Relaxed);
        header
            .req_output_channels
            .store(output_channels, Ordering::Relaxed);
        header
            .req_input_midi_count
            .store(input_midi_count, Ordering::Relaxed);
        header
            .req_input_param_count
            .store(input_param_count, Ordering::Relaxed);
        header
            .req_sample_rate_bits
            .store(sample_rate.to_bits(), Ordering::Relaxed);
        header.req_flags.store(flags, Ordering::Relaxed);
        header.request_seq.store(seq, Ordering::Relaxed);
        header.response_status.store(STATUS_OK, Ordering::Relaxed);
        header.response_code.store(0, Ordering::Relaxed);

        // Publish all payload writes before transitioning to REQUEST_PENDING.
        header.state.store(STATE_REQUEST_PENDING, Ordering::Release);
        self.mapping.signal_request();
        seq
    }

    fn wait_and_read_response(
        &mut self,
        expected_seq: u64,
        midi_out: &mut [SharedMidiEvent],
        params_out: &mut [SharedParamChange],
        mut copy_audio: impl FnMut(&SharedMapping, &RealtimeLayout, u32),
    ) -> Result<RealtimeBlockReport, RealtimeIpcError> {
        let header = header_ref(&self.mapping);
        let deadline_at = Instant::now() + self.deadline;
        let mut spins = 0u32;

        loop {
            let state = header.state.load(Ordering::Acquire);
            if state == STATE_RESPONSE_READY {
                break;
            }
            if state == STATE_CLOSED || header.helper_attached.load(Ordering::Acquire) == 0 {
                self.faulted = true;
                return Err(RealtimeIpcError::HelperDisconnected);
            }
            if self
                .helper_eof
                .as_ref()
                .is_some_and(|eof| eof.load(Ordering::Acquire))
            {
                self.faulted = true;
                header.state.store(STATE_CLOSED, Ordering::Release);
                return Err(RealtimeIpcError::HelperDisconnected);
            }

            if spins < 128 {
                spins += 1;
                std::hint::spin_loop();
                continue;
            }

            let now = Instant::now();
            if now >= deadline_at {
                self.faulted = true;
                header.shutdown_requested.store(1, Ordering::Release);
                header.state.store(STATE_CLOSED, Ordering::Release);
                return Err(RealtimeIpcError::DeadlineExceeded(self.deadline));
            }
            self.mapping
                .wait_for_response_step(deadline_at.saturating_duration_since(now));
        }

        // Validate generation and sequence before consuming any response data.
        let resp_gen = header.response_generation.load(Ordering::Acquire);
        if resp_gen != self.generation {
            self.faulted = true;
            header.state.store(STATE_CLOSED, Ordering::Release);
            return Err(RealtimeIpcError::StaleGeneration {
                expected: self.generation,
                actual: resp_gen,
            });
        }
        let resp_seq = header.response_seq.load(Ordering::Acquire);
        if resp_seq != expected_seq {
            self.faulted = true;
            header.state.store(STATE_CLOSED, Ordering::Release);
            return Err(RealtimeIpcError::StaleSequence {
                expected: expected_seq,
                actual: resp_seq,
            });
        }

        let status = header.response_status.load(Ordering::Acquire);
        let code = header.response_code.load(Ordering::Acquire);
        let resp_channels = header.resp_output_channels.load(Ordering::Acquire);
        let raw_midi_count = header.resp_output_midi_count.load(Ordering::Acquire) as usize;
        let raw_param_count = header.resp_output_param_count.load(Ordering::Acquire) as usize;
        let dropped_midi = header.resp_dropped_output_midi.load(Ordering::Acquire);
        let dropped_params = header.resp_dropped_output_params.load(Ordering::Acquire);

        let result = match status {
            STATUS_OK => {
                copy_audio(&self.mapping, &self.layout, resp_channels);

                let max_midi = self.layout.config.max_output_midi as usize;
                let midi_available = raw_midi_count.min(max_midi);
                let midi_copy = midi_available.min(midi_out.len());
                let extra_dropped_midi = (midi_available - midi_copy) as u32;
                // SAFETY: `STATE_RESPONSE_READY` gives the host exclusive read access until we
                // reset `STATE_IDLE`, and `midi_copy <= max_output_midi`.
                unsafe {
                    for (idx, dst) in midi_out.iter_mut().take(midi_copy).enumerate() {
                        *dst = read_elem(&self.mapping, self.layout.output_midi_offset, idx);
                    }
                }

                let max_params = self.layout.config.max_output_params as usize;
                let params_available = raw_param_count.min(max_params);
                let params_copy = params_available.min(params_out.len());
                let extra_dropped_params = (params_available - params_copy) as u32;
                // SAFETY: `params_copy <= max_output_params`.
                unsafe {
                    for (idx, dst) in params_out.iter_mut().take(params_copy).enumerate() {
                        *dst = read_elem(&self.mapping, self.layout.output_param_offset, idx);
                    }
                }

                Ok(RealtimeBlockReport {
                    output_midi_count: midi_copy,
                    output_param_count: params_copy,
                    dropped_output_midi: dropped_midi.saturating_add(extra_dropped_midi),
                    dropped_output_params: dropped_params.saturating_add(extra_dropped_params),
                })
            }
            STATUS_NOT_PROCESSING => Err(RealtimeIpcError::NotProcessing),
            STATUS_PROCESS_FAILED => Err(RealtimeIpcError::ProcessFailed(code)),
            STATUS_INVALID_BOUNDS => Err(RealtimeIpcError::BoundsExceeded {
                field: "helper_validation",
                requested: code.max(0) as usize,
                max: 0,
            }),
            STATUS_STALE_GENERATION => {
                self.faulted = true;
                header.state.store(STATE_CLOSED, Ordering::Release);
                return Err(RealtimeIpcError::StaleGeneration {
                    expected: self.generation,
                    actual: resp_gen,
                });
            }
            _ => Err(RealtimeIpcError::HelperInternalError(code)),
        };

        // Return the slot to IDLE for the next block.
        header.state.store(STATE_IDLE, Ordering::Release);
        result
    }
}

impl Drop for RealtimeAudioHost {
    fn drop(&mut self) {
        self.close();
    }
}

// ============================================================================
// Helper-side server (`RealtimeAudioServer`)
// ============================================================================

/// Helper-side endpoint for the bounded shared-memory realtime audio transport.
///
/// Pre-allocates reusable audio/MIDI/parameter scratch buffers once on attachment so steady-state
/// block handling in [`Self::poll_and_process`] performs no per-block allocations.
pub struct RealtimeAudioServer {
    mapping: SharedMapping,
    layout: RealtimeLayout,
    generation: u64,
    // Pre-allocated scratch storage owned by the helper audio worker thread.
    flat_buffers: AudioBuffers,
    bus_buffers: BusAudioBuffers,
    input_midi_scratch: Vec<SharedMidiEvent>,
    input_param_scratch: Vec<SharedParamChange>,
    output_midi_scratch: Vec<SharedMidiEvent>,
    output_param_scratch: Vec<SharedParamChange>,
    idle_iters: u32,
}

/// Request view handed to a server block handler callback.
pub struct RealtimeServerRequest<'a> {
    /// Whether this request uses flat `AudioBuffers` (`false`) or multi-bus `BusAudioBuffers` (`true`).
    pub is_bus_mode: bool,
    /// Number of frames requested for this block.
    pub frames: usize,
    /// Sample rate in Hz for this block.
    pub sample_rate: f64,
    /// Request option flags (e.g. [`RT_FLAG_DRAIN_OUTPUT_PARAMS`]).
    pub flags: u32,
    /// Timestamped input MIDI events for this block.
    pub input_midi: &'a [SharedMidiEvent],
    /// Sample-accurate input parameter changes for this block.
    pub input_params: &'a [SharedParamChange],
}

/// Mutable output buffers filled by the server block handler.
pub struct RealtimeServerResponse<'a> {
    /// Output MIDI events emitted by the plugin (push up to capacity; extras counted as dropped).
    pub output_midi: &'a mut Vec<SharedMidiEvent>,
    /// Output parameter changes emitted by the plugin (push up to capacity).
    pub output_params: &'a mut Vec<SharedParamChange>,
    /// Count of output MIDI events that could not fit in the fixed SHM capacity.
    pub dropped_output_midi: u32,
    /// Count of output parameter changes that could not fit in the fixed SHM capacity.
    pub dropped_output_params: u32,
}

/// Result of one [`RealtimeAudioServer::poll_and_process`] step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerPollOutcome {
    /// No request was pending yet.
    Idle,
    /// One audio block was processed and published back to the host.
    Processed,
    /// The host requested shutdown or closed the mapping; the worker should exit.
    Shutdown,
}

impl RealtimeAudioServer {
    /// Open and validate an existing host-created shared-memory mapping and mark the helper
    /// attached.
    pub fn attach(
        descriptor: &RealtimeTransportDescriptor,
        config: RealtimeTransportConfig,
        expected_generation: u64,
    ) -> Result<Self, RealtimeIpcError> {
        let layout = config.validate()?;
        if descriptor.total_bytes as usize != layout.total_bytes {
            return Err(RealtimeIpcError::InvalidLayout {
                reason: "descriptor total_bytes does not match config layout",
            });
        }
        let mapping = SharedMapping::open(descriptor)?;
        validate_header(&mapping, &layout, expected_generation)?;

        let max_in_ch = config.max_input_channels as usize;
        let max_out_ch = config.max_output_channels as usize;
        let max_frames = config.max_frames as usize;

        let flat_buffers = AudioBuffers::new(max_in_ch, max_out_ch, max_frames, 44100.0);
        let bus_buffers = BusAudioBuffers {
            inputs: Vec::with_capacity(config.max_input_buses as usize),
            outputs: Vec::with_capacity(config.max_output_buses as usize),
            sample_rate: 44100.0,
            block_size: max_frames,
        };

        let header = header_ref(&mapping);
        header.helper_attached.store(1, Ordering::Release);

        Ok(Self {
            mapping,
            layout,
            generation: expected_generation,
            flat_buffers,
            bus_buffers,
            input_midi_scratch: Vec::with_capacity(config.max_input_midi as usize),
            input_param_scratch: Vec::with_capacity(config.max_input_params as usize),
            output_midi_scratch: Vec::with_capacity(config.max_output_midi as usize),
            output_param_scratch: Vec::with_capacity(config.max_output_params as usize),
            idle_iters: 0,
        })
    }

    /// Return the validated layout for this mapping.
    pub fn layout(&self) -> &RealtimeLayout {
        &self.layout
    }

    /// Mark the mapping closed and detached so the host never waits for a stopped worker.
    pub fn detach(&mut self) {
        let header = header_ref(&self.mapping);
        header.helper_attached.store(0, Ordering::Release);
        header.state.store(STATE_CLOSED, Ordering::Release);
        self.mapping.signal_response();
    }

    /// Wait briefly when no request is pending (adaptive spin -> yield -> short sleep / Win32 event).
    pub fn wait_step(&mut self) {
        self.idle_iters = self.idle_iters.saturating_add(1);
        self.mapping.wait_for_request_step(self.idle_iters);
    }

    /// Poll for a pending host audio block request and, if present, execute `handler` and publish
    /// the response back to shared memory.
    pub fn poll_and_process<F>(&mut self, handler: F) -> ServerPollOutcome
    where
        F: FnOnce(
            &RealtimeServerRequest<'_>,
            &mut AudioBuffers,
            &mut BusAudioBuffers,
            &mut RealtimeServerResponse<'_>,
        ) -> Result<(), RealtimeIpcError>,
    {
        let header = header_ref(&self.mapping);
        if header.shutdown_requested.load(Ordering::Acquire) != 0
            || header.state.load(Ordering::Acquire) == STATE_CLOSED
        {
            return ServerPollOutcome::Shutdown;
        }

        if header
            .state
            .compare_exchange(
                STATE_REQUEST_PENDING,
                STATE_PROCESSING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return ServerPollOutcome::Idle;
        }

        self.idle_iters = 0;
        let req_seq = header.request_seq.load(Ordering::Acquire);
        let actual_gen = header.generation.load(Ordering::Acquire);
        if actual_gen != self.generation {
            self.publish_error(req_seq, actual_gen, STATUS_STALE_GENERATION, 0);
            return ServerPollOutcome::Processed;
        }

        let mode = header.req_mode.load(Ordering::Acquire);
        let frames = header.req_frames.load(Ordering::Acquire) as usize;
        let req_in_buses = header.req_input_buses.load(Ordering::Acquire) as usize;
        let req_out_buses = header.req_output_buses.load(Ordering::Acquire) as usize;
        let req_in_ch = header.req_input_channels.load(Ordering::Acquire) as usize;
        let req_out_ch = header.req_output_channels.load(Ordering::Acquire) as usize;
        let req_midi = header.req_input_midi_count.load(Ordering::Acquire) as usize;
        let req_params = header.req_input_param_count.load(Ordering::Acquire) as usize;
        let sample_rate = f64::from_bits(header.req_sample_rate_bits.load(Ordering::Acquire));
        let flags = header.req_flags.load(Ordering::Acquire);

        let cfg = self.layout.config;
        if frames > cfg.max_frames as usize
            || req_in_buses > cfg.max_input_buses as usize
            || req_out_buses > cfg.max_output_buses as usize
            || req_in_ch > cfg.max_input_channels as usize
            || req_out_ch > cfg.max_output_channels as usize
            || req_midi > cfg.max_input_midi as usize
            || req_params > cfg.max_input_params as usize
            || (mode != RT_MODE_FLAT && mode != RT_MODE_BUSES)
        {
            self.publish_error(
                req_seq,
                self.generation,
                STATUS_INVALID_BOUNDS,
                frames as i32,
            );
            return ServerPollOutcome::Processed;
        }

        // Load input MIDI and parameter records into pre-allocated scratch vecs.
        self.input_midi_scratch.clear();
        self.input_param_scratch.clear();
        self.output_midi_scratch.clear();
        self.output_param_scratch.clear();

        // SAFETY: we hold exclusive `STATE_PROCESSING` phase ownership and all counts were
        // validated against `cfg` above.
        unsafe {
            for idx in 0..req_midi {
                self.input_midi_scratch.push(read_elem(
                    &self.mapping,
                    self.layout.input_midi_offset,
                    idx,
                ));
            }
            for idx in 0..req_params {
                self.input_param_scratch.push(read_elem(
                    &self.mapping,
                    self.layout.input_param_offset,
                    idx,
                ));
            }
        }

        let max_frames = cfg.max_frames as usize;
        let is_bus_mode = mode == RT_MODE_BUSES;

        if !is_bus_mode {
            // Resize reusable flat buffers without shrinking capacity so steady state allocates 0.
            resize_channel_matrix(&mut self.flat_buffers.inputs, req_in_ch, frames);
            resize_channel_matrix(&mut self.flat_buffers.outputs, req_out_ch, frames);
            self.flat_buffers.sample_rate = sample_rate;
            self.flat_buffers.block_size = frames;
            for ch_buf in &mut self.flat_buffers.outputs {
                ch_buf.fill(0.0);
            }
            // SAFETY: `req_in_ch <= max_input_channels` and `frames <= max_frames`.
            unsafe {
                for (ch, dst) in self.flat_buffers.inputs.iter_mut().enumerate() {
                    read_audio_channel(
                        &self.mapping,
                        self.layout.input_audio_offset,
                        max_frames,
                        ch,
                        dst,
                        frames,
                    );
                }
            }
        } else {
            self.bus_buffers.sample_rate = sample_rate;
            self.bus_buffers.block_size = frames;
            // Rebuild bus views from descriptors while reusing existing Vec allocations where possible.
            self.bus_buffers
                .inputs
                .resize_with(req_in_buses, || crate::audio::AudioBusBuffer {
                    channels: Vec::new(),
                    active: true,
                });
            self.bus_buffers
                .outputs
                .resize_with(req_out_buses, || crate::audio::AudioBusBuffer {
                    channels: Vec::new(),
                    active: true,
                });

            let mut valid_buses = true;
            // SAFETY: `req_in_buses <= max_input_buses`, `req_out_buses <= max_output_buses`.
            unsafe {
                for (bus_idx, bus) in self.bus_buffers.inputs.iter_mut().enumerate() {
                    let desc: SharedBusDesc =
                        read_elem(&self.mapping, self.layout.input_bus_desc_offset, bus_idx);
                    let start = desc.channel_offset as usize;
                    let count = desc.channel_count as usize;
                    if start.saturating_add(count) > cfg.max_input_channels as usize {
                        valid_buses = false;
                        break;
                    }
                    bus.active = desc.active != 0;
                    resize_channel_matrix(&mut bus.channels, count, frames);
                    for (local_ch, dst) in bus.channels.iter_mut().enumerate() {
                        read_audio_channel(
                            &self.mapping,
                            self.layout.input_audio_offset,
                            max_frames,
                            start + local_ch,
                            dst,
                            frames,
                        );
                    }
                }
                if valid_buses {
                    for (bus_idx, bus) in self.bus_buffers.outputs.iter_mut().enumerate() {
                        let desc: SharedBusDesc =
                            read_elem(&self.mapping, self.layout.output_bus_desc_offset, bus_idx);
                        let start = desc.channel_offset as usize;
                        let count = desc.channel_count as usize;
                        if start.saturating_add(count) > cfg.max_output_channels as usize {
                            valid_buses = false;
                            break;
                        }
                        bus.active = desc.active != 0;
                        resize_channel_matrix(&mut bus.channels, count, frames);
                        for ch_buf in &mut bus.channels {
                            ch_buf.fill(0.0);
                        }
                    }
                }
            }
            if !valid_buses {
                self.publish_error(req_seq, self.generation, STATUS_INVALID_BOUNDS, 0);
                return ServerPollOutcome::Processed;
            }
        }

        let request = RealtimeServerRequest {
            is_bus_mode,
            frames,
            sample_rate,
            flags,
            input_midi: &self.input_midi_scratch,
            input_params: &self.input_param_scratch,
        };
        let mut response = RealtimeServerResponse {
            output_midi: &mut self.output_midi_scratch,
            output_params: &mut self.output_param_scratch,
            dropped_output_midi: 0,
            dropped_output_params: 0,
        };

        let outcome = handler(
            &request,
            &mut self.flat_buffers,
            &mut self.bus_buffers,
            &mut response,
        );

        let dropped_midi = response.dropped_output_midi;
        let dropped_params = response.dropped_output_params;

        match outcome {
            Ok(()) => {
                let mut total_out_channels = 0usize;
                // SAFETY: we still own `STATE_PROCESSING`; all writes are bounded by `cfg`.
                unsafe {
                    if !is_bus_mode {
                        let ch_count = self
                            .flat_buffers
                            .outputs
                            .len()
                            .min(cfg.max_output_channels as usize);
                        for (ch, src) in self.flat_buffers.outputs.iter().take(ch_count).enumerate()
                        {
                            write_audio_channel(
                                &self.mapping,
                                self.layout.output_audio_offset,
                                max_frames,
                                ch,
                                src,
                                frames,
                            );
                        }
                        total_out_channels = ch_count;
                    } else {
                        for bus in &self.bus_buffers.outputs {
                            for src in &bus.channels {
                                if total_out_channels >= cfg.max_output_channels as usize {
                                    break;
                                }
                                write_audio_channel(
                                    &self.mapping,
                                    self.layout.output_audio_offset,
                                    max_frames,
                                    total_out_channels,
                                    src,
                                    frames,
                                );
                                total_out_channels += 1;
                            }
                        }
                    }

                    let max_out_midi = cfg.max_output_midi as usize;
                    let midi_count = self.output_midi_scratch.len().min(max_out_midi);
                    let extra_midi_drop = (self.output_midi_scratch.len() - midi_count) as u32;
                    for (idx, &ev) in self.output_midi_scratch.iter().take(midi_count).enumerate() {
                        write_elem(&self.mapping, self.layout.output_midi_offset, idx, ev);
                    }

                    let max_out_params = cfg.max_output_params as usize;
                    let param_count = self.output_param_scratch.len().min(max_out_params);
                    let extra_param_drop = (self.output_param_scratch.len() - param_count) as u32;
                    for (idx, &param) in self
                        .output_param_scratch
                        .iter()
                        .take(param_count)
                        .enumerate()
                    {
                        write_elem(&self.mapping, self.layout.output_param_offset, idx, param);
                    }

                    let header = header_ref(&self.mapping);
                    header
                        .resp_output_buses
                        .store(req_out_buses as u32, Ordering::Relaxed);
                    header
                        .resp_output_channels
                        .store(total_out_channels as u32, Ordering::Relaxed);
                    header
                        .resp_output_midi_count
                        .store(midi_count as u32, Ordering::Relaxed);
                    header
                        .resp_output_param_count
                        .store(param_count as u32, Ordering::Relaxed);
                    header.resp_dropped_output_midi.store(
                        dropped_midi.saturating_add(extra_midi_drop),
                        Ordering::Relaxed,
                    );
                    header.resp_dropped_output_params.store(
                        dropped_params.saturating_add(extra_param_drop),
                        Ordering::Relaxed,
                    );
                    header.response_status.store(STATUS_OK, Ordering::Relaxed);
                    header.response_code.store(0, Ordering::Relaxed);
                    header.response_seq.store(req_seq, Ordering::Relaxed);
                    header
                        .response_generation
                        .store(self.generation, Ordering::Relaxed);
                    header.state.store(STATE_RESPONSE_READY, Ordering::Release);
                    self.mapping.signal_response();
                }
            }
            Err(RealtimeIpcError::NotProcessing) => {
                self.publish_error(req_seq, self.generation, STATUS_NOT_PROCESSING, 0);
            }
            Err(RealtimeIpcError::ProcessFailed(code)) => {
                self.publish_error(req_seq, self.generation, STATUS_PROCESS_FAILED, code);
            }
            Err(RealtimeIpcError::BoundsExceeded { requested, .. }) => {
                self.publish_error(
                    req_seq,
                    self.generation,
                    STATUS_INVALID_BOUNDS,
                    requested as i32,
                );
            }
            Err(_) => {
                self.publish_error(req_seq, self.generation, STATUS_INTERNAL_ERROR, -1);
            }
        }

        ServerPollOutcome::Processed
    }

    fn publish_error(&self, req_seq: u64, generation: u64, status: u32, code: i32) {
        let header = header_ref(&self.mapping);
        header.resp_output_buses.store(0, Ordering::Relaxed);
        header.resp_output_channels.store(0, Ordering::Relaxed);
        header.resp_output_midi_count.store(0, Ordering::Relaxed);
        header.resp_output_param_count.store(0, Ordering::Relaxed);
        header.resp_dropped_output_midi.store(0, Ordering::Relaxed);
        header
            .resp_dropped_output_params
            .store(0, Ordering::Relaxed);
        header.response_status.store(status, Ordering::Relaxed);
        header.response_code.store(code, Ordering::Relaxed);
        header.response_seq.store(req_seq, Ordering::Relaxed);
        header
            .response_generation
            .store(generation, Ordering::Relaxed);
        header.state.store(STATE_RESPONSE_READY, Ordering::Release);
        self.mapping.signal_response();
    }
}

impl Drop for RealtimeAudioServer {
    fn drop(&mut self) {
        self.detach();
    }
}

fn resize_channel_matrix(channels: &mut Vec<Vec<f32>>, count: usize, frames: usize) {
    if channels.len() < count {
        channels.resize_with(count, || vec![0.0; frames]);
    } else if channels.len() > count {
        channels.truncate(count);
    }
    for ch in channels.iter_mut() {
        ch.resize(frames, 0.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn layout_validation_accepts_defaults_and_rejects_out_of_bounds_configs() {
        let default_layout = RealtimeTransportConfig::default()
            .validate()
            .expect("default config must validate");
        assert!(default_layout.total_bytes > std::mem::size_of::<SharedHeader>());
        assert!(default_layout.total_bytes <= MAX_RT_MAPPING_BYTES);
        assert_eq!(default_layout.input_bus_desc_offset % 64, 0);
        assert_eq!(default_layout.output_bus_desc_offset % 64, 0);
        assert_eq!(default_layout.input_audio_offset % 64, 0);
        assert_eq!(default_layout.output_audio_offset % 64, 0);
        assert_eq!(default_layout.input_midi_offset % 64, 0);
        assert_eq!(default_layout.output_midi_offset % 64, 0);
        assert_eq!(default_layout.input_param_offset % 64, 0);
        assert_eq!(default_layout.output_param_offset % 64, 0);

        let zero_frames = RealtimeTransportConfig {
            max_frames: 0,
            ..Default::default()
        };
        assert!(matches!(
            zero_frames.validate(),
            Err(RealtimeIpcError::InvalidLayout { .. })
        ));

        let too_many_frames = RealtimeTransportConfig {
            max_frames: (MAX_RT_FRAMES + 1) as u32,
            ..Default::default()
        };
        assert!(matches!(
            too_many_frames.validate(),
            Err(RealtimeIpcError::BoundsExceeded {
                field: "max_frames",
                ..
            })
        ));

        let too_many_channels = RealtimeTransportConfig {
            max_output_channels: (MAX_RT_CHANNELS + 1) as u32,
            ..Default::default()
        };
        assert!(matches!(
            too_many_channels.validate(),
            Err(RealtimeIpcError::BoundsExceeded {
                field: "max_output_channels",
                ..
            })
        ));

        let too_many_buses = RealtimeTransportConfig {
            max_input_buses: (MAX_RT_BUSES + 1) as u32,
            ..Default::default()
        };
        assert!(matches!(
            too_many_buses.validate(),
            Err(RealtimeIpcError::BoundsExceeded {
                field: "max_input_buses",
                ..
            })
        ));

        let too_many_midi = RealtimeTransportConfig {
            max_input_midi: (MAX_RT_INPUT_MIDI + 1) as u32,
            ..Default::default()
        };
        assert!(matches!(
            too_many_midi.validate(),
            Err(RealtimeIpcError::BoundsExceeded {
                field: "max_input_midi",
                ..
            })
        ));

        let too_many_params = RealtimeTransportConfig {
            max_output_params: (MAX_RT_OUTPUT_PARAMS + 1) as u32,
            ..Default::default()
        };
        assert!(matches!(
            too_many_params.validate(),
            Err(RealtimeIpcError::BoundsExceeded {
                field: "max_output_params",
                ..
            })
        ));

        let channels_without_bus = RealtimeTransportConfig {
            max_input_buses: 0,
            max_input_channels: 2,
            ..Default::default()
        };
        assert!(matches!(
            channels_without_bus.validate(),
            Err(RealtimeIpcError::InvalidLayout { .. })
        ));
    }

    #[test]
    fn shared_midi_event_round_trips_all_midi_variants_and_plugin_events() {
        let events = [
            MidiEvent::NoteOn {
                channel: MidiChannel::Ch1,
                note: 60,
                velocity: 112,
            },
            MidiEvent::NoteOff {
                channel: MidiChannel::Ch2,
                note: 60,
                velocity: 0,
            },
            MidiEvent::ControlChange {
                channel: MidiChannel::Ch3,
                controller: 74,
                value: 99,
            },
            MidiEvent::ProgramChange {
                channel: MidiChannel::Ch4,
                program: 17,
            },
            MidiEvent::PitchBend {
                channel: MidiChannel::Ch5,
                value: 12345,
            },
            MidiEvent::ChannelAftertouch {
                channel: MidiChannel::Ch6,
                pressure: 88,
            },
            MidiEvent::PolyAftertouch {
                channel: MidiChannel::Ch7,
                note: 64,
                pressure: 77,
            },
        ];
        for (i, &event) in events.iter().enumerate() {
            let encoded = SharedMidiEvent::from_midi_event(event, i as i32 * 13);
            assert_eq!(encoded.sample_offset, i as i32 * 13);
            assert_eq!(encoded.to_midi_event(), Some(event));
        }

        let tuned = SharedMidiEvent::tuned_note_on(MidiChannel::Ch10, 69, 100, -25.5, 42);
        assert!(tuned.is_tuned_note_on());
        assert_eq!(tuned.tuning_cents, -25.5);
        assert_eq!(tuned.sample_offset, 42);

        let plugin_ev = PluginEvent {
            bus_index: 1,
            sample_offset: 31,
            ppq_position: 0.0,
            flags: 3,
            data: PluginEventData::NoteOn {
                channel: 2,
                pitch: 64,
                tuning: 12.5,
                velocity: 1.0,
                length: 0,
                note_id: 99,
            },
        };
        let encoded = SharedMidiEvent::from_plugin_event(&plugin_ev).expect("encode plugin event");
        let decoded = encoded.to_plugin_event().expect("decode plugin event");
        assert_eq!(decoded, plugin_ev);

        // Pointer-backed SysEx is rejected cleanly so no heap allocation happens on SHM.
        let sysex = PluginEvent::sysex(vec![0xf0, 0x7d, 0x01, 0xf7]);
        assert!(SharedMidiEvent::from_plugin_event(&sysex).is_none());
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn round_trip_audio_timestamped_midi_and_parameters_across_shared_memory() {
        let cfg = RealtimeTransportConfig {
            max_input_buses: 2,
            max_output_buses: 2,
            max_input_channels: 2,
            max_output_channels: 2,
            max_frames: 64,
            max_input_midi: 8,
            max_output_midi: 8,
            max_input_params: 8,
            max_output_params: 8,
        };
        let generation = 7;
        let mut host =
            RealtimeAudioHost::create(cfg, generation, Duration::from_secs(2)).expect("create");
        let desc = host.descriptor().clone();

        let server_thread = thread::spawn(move || {
            let mut server =
                RealtimeAudioServer::attach(&desc, cfg, generation).expect("server attach");
            loop {
                match server.poll_and_process(|req, flat, _buses, resp| {
                    assert!(!req.is_bus_mode);
                    assert_eq!(req.frames, 16);
                    assert_eq!(req.sample_rate, 48_000.0);
                    assert_eq!(req.input_midi.len(), 2);
                    assert_eq!(req.input_midi[0].sample_offset, 3);
                    assert_eq!(req.input_midi[1].sample_offset, 11);
                    assert_eq!(req.input_params.len(), 1);
                    assert_eq!(req.input_params[0].id, 42);
                    assert_eq!(req.input_params[0].sample_offset, 5);
                    assert!((req.input_params[0].value - 0.75).abs() < 1e-12);

                    let gain = req.input_params[0].value as f32;
                    for (out_ch, in_ch) in flat.outputs.iter_mut().zip(&flat.inputs) {
                        for (o, &i) in out_ch.iter_mut().zip(in_ch) {
                            *o = i * gain;
                        }
                    }

                    // Echo MIDI with +1 frame offset and emit a parameter feedback point.
                    for &ev in req.input_midi {
                        let mut echoed = ev;
                        echoed.sample_offset += 1;
                        resp.output_midi.push(echoed);
                    }
                    resp.output_params.push(SharedParamChange {
                        id: 42,
                        sample_offset: 15,
                        value: 0.5,
                    });
                    Ok(())
                }) {
                    ServerPollOutcome::Idle => server.wait_step(),
                    ServerPollOutcome::Processed => {}
                    ServerPollOutcome::Shutdown => break,
                }
            }
        });

        // Wait briefly for server to attach.
        let wait_attach = Instant::now() + Duration::from_secs(2);
        while !host.is_helper_attached() {
            assert!(Instant::now() < wait_attach, "server never attached");
            thread::sleep(Duration::from_millis(1));
        }

        let in_l: Vec<f32> = (0..16).map(|i| i as f32 * 0.1).collect();
        let in_r: Vec<f32> = (0..16).map(|i| -(i as f32) * 0.05).collect();
        let mut out_l = vec![0.0f32; 16];
        let mut out_r = vec![0.0f32; 16];
        let midi_in = [
            SharedMidiEvent::from_midi_event(
                MidiEvent::NoteOn {
                    channel: MidiChannel::Ch1,
                    note: 60,
                    velocity: 100,
                },
                3,
            ),
            SharedMidiEvent::from_midi_event(
                MidiEvent::NoteOff {
                    channel: MidiChannel::Ch1,
                    note: 60,
                    velocity: 0,
                },
                11,
            ),
        ];
        let params_in = [SharedParamChange {
            id: 42,
            sample_offset: 5,
            value: 0.75,
        }];
        let mut midi_out = [SharedMidiEvent::default(); 8];
        let mut params_out = [SharedParamChange::default(); 8];

        let report = host
            .process_block(
                &[&in_l, &in_r],
                &mut [&mut out_l, &mut out_r],
                16,
                48_000.0,
                &midi_in,
                &params_in,
                &mut midi_out,
                &mut params_out,
                RT_FLAG_DRAIN_OUTPUT_PARAMS,
            )
            .expect("process_block");

        assert_eq!(report.output_midi_count, 2);
        assert_eq!(report.output_param_count, 1);
        assert_eq!(midi_out[0].sample_offset, 4);
        assert_eq!(midi_out[1].sample_offset, 12);
        assert_eq!(params_out[0].id, 42);
        assert_eq!(params_out[0].value, 0.5);
        for i in 0..16 {
            assert!((out_l[i] - in_l[i] * 0.75).abs() < 1e-6);
            assert!((out_r[i] - in_r[i] * 0.75).abs() < 1e-6);
        }

        // Oversized block must be rejected with BoundsExceeded without faulting the transport.
        let mut big = vec![0.0f32; 128];
        let err = host
            .process_block(
                &[],
                &mut [&mut big],
                128,
                48_000.0,
                &[],
                &[],
                &mut midi_out,
                &mut params_out,
                0,
            )
            .expect_err("oversized block must fail");
        assert!(matches!(
            err,
            RealtimeIpcError::BoundsExceeded {
                field: "frames",
                requested: 128,
                max: 64
            }
        ));
        assert!(!host.is_faulted());

        host.close();
        server_thread.join().expect("server thread exits cleanly");
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn deadline_timeout_stale_generation_stale_sequence_and_helper_death_fail_cleanly() {
        let cfg = RealtimeTransportConfig {
            max_input_buses: 1,
            max_output_buses: 1,
            max_input_channels: 2,
            max_output_channels: 2,
            max_frames: 32,
            max_input_midi: 4,
            max_output_midi: 4,
            max_input_params: 4,
            max_output_params: 4,
        };

        // 1. Deadline timeout when helper never answers.
        {
            let mut host =
                RealtimeAudioHost::create(cfg, 10, Duration::from_millis(25)).expect("create host");
            header_ref(&host.mapping)
                .helper_attached
                .store(1, Ordering::Release);
            let mut out = vec![0.0f32; 16];
            let started = Instant::now();
            let err = host
                .process_block(
                    &[],
                    &mut [&mut out],
                    16,
                    48_000.0,
                    &[],
                    &[],
                    &mut [],
                    &mut [],
                    0,
                )
                .expect_err("hung helper must hit deadline");
            assert!(matches!(err, RealtimeIpcError::DeadlineExceeded(_)));
            assert!(started.elapsed() < Duration::from_secs(1));
            assert!(host.is_faulted());
            // Subsequent calls fail immediately as TransportFaulted without waiting.
            let second = host
                .process_block(
                    &[],
                    &mut [&mut out],
                    16,
                    48_000.0,
                    &[],
                    &[],
                    &mut [],
                    &mut [],
                    0,
                )
                .expect_err("faulted transport rejects follow-up blocks");
            assert!(matches!(second, RealtimeIpcError::TransportFaulted));
        }

        // 2. Helper death via EOF flag aborts immediately (well before long deadline).
        {
            let mut host =
                RealtimeAudioHost::create(cfg, 11, Duration::from_secs(10)).expect("create host");
            header_ref(&host.mapping)
                .helper_attached
                .store(1, Ordering::Release);
            let eof = Arc::new(AtomicBool::new(false));
            host.set_helper_eof_flag(Arc::clone(&eof));
            let eof_writer = Arc::clone(&eof);
            let killer = thread::spawn(move || {
                thread::sleep(Duration::from_millis(15));
                eof_writer.store(true, Ordering::Release);
            });
            let mut out = vec![0.0f32; 16];
            let started = Instant::now();
            let err = host
                .process_block(
                    &[],
                    &mut [&mut out],
                    16,
                    48_000.0,
                    &[],
                    &[],
                    &mut [],
                    &mut [],
                    0,
                )
                .expect_err("helper crash EOF must abort block");
            killer.join().unwrap();
            assert!(matches!(err, RealtimeIpcError::HelperDisconnected));
            assert!(started.elapsed() < Duration::from_secs(1));
            assert!(host.is_faulted());
        }

        // 3. Stale generation response is rejected and faults transport.
        {
            let mut host =
                RealtimeAudioHost::create(cfg, 12, Duration::from_secs(2)).expect("create host");
            let desc = host.descriptor().clone();
            let rogue = thread::spawn(move || {
                let mapping = SharedMapping::open(&desc).expect("open");
                let header = header_ref(&mapping);
                header.helper_attached.store(1, Ordering::Release);
                while header.state.load(Ordering::Acquire) != STATE_REQUEST_PENDING {
                    thread::yield_now();
                }
                let seq = header.request_seq.load(Ordering::Acquire);
                header.response_seq.store(seq, Ordering::Relaxed);
                header.response_generation.store(999, Ordering::Relaxed);
                header.response_status.store(STATUS_OK, Ordering::Relaxed);
                header.state.store(STATE_RESPONSE_READY, Ordering::Release);
            });
            while !host.is_helper_attached() {
                thread::yield_now();
            }
            let mut out = vec![0.0f32; 16];
            let err = host
                .process_block(
                    &[],
                    &mut [&mut out],
                    16,
                    48_000.0,
                    &[],
                    &[],
                    &mut [],
                    &mut [],
                    0,
                )
                .expect_err("stale generation must be rejected");
            rogue.join().unwrap();
            assert!(matches!(
                err,
                RealtimeIpcError::StaleGeneration {
                    expected: 12,
                    actual: 999
                }
            ));
            assert!(host.is_faulted());
        }

        // 4. Stale sequence response is rejected and faults transport.
        {
            let mut host =
                RealtimeAudioHost::create(cfg, 13, Duration::from_secs(2)).expect("create host");
            let desc = host.descriptor().clone();
            let rogue = thread::spawn(move || {
                let mapping = SharedMapping::open(&desc).expect("open");
                let header = header_ref(&mapping);
                header.helper_attached.store(1, Ordering::Release);
                while header.state.load(Ordering::Acquire) != STATE_REQUEST_PENDING {
                    thread::yield_now();
                }
                header.response_seq.store(777, Ordering::Relaxed);
                header.response_generation.store(13, Ordering::Relaxed);
                header.response_status.store(STATUS_OK, Ordering::Relaxed);
                header.state.store(STATE_RESPONSE_READY, Ordering::Release);
            });
            while !host.is_helper_attached() {
                thread::yield_now();
            }
            let mut out = vec![0.0f32; 16];
            let err = host
                .process_block(
                    &[],
                    &mut [&mut out],
                    16,
                    48_000.0,
                    &[],
                    &[],
                    &mut [],
                    &mut [],
                    0,
                )
                .expect_err("stale sequence must be rejected");
            rogue.join().unwrap();
            assert!(matches!(
                err,
                RealtimeIpcError::StaleSequence {
                    expected: 1,
                    actual: 777
                }
            ));
            assert!(host.is_faulted());
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn bus_audio_round_trip_preserves_multi_bus_topology_and_inactive_flags() {
        let cfg = RealtimeTransportConfig {
            max_input_buses: 2,
            max_output_buses: 2,
            max_input_channels: 3,
            max_output_channels: 3,
            max_frames: 32,
            max_input_midi: 4,
            max_output_midi: 4,
            max_input_params: 4,
            max_output_params: 4,
        };
        let mut host = RealtimeAudioHost::create(cfg, 21, Duration::from_secs(2)).expect("create");
        let desc = host.descriptor().clone();

        let server_thread = thread::spawn(move || {
            let mut server = RealtimeAudioServer::attach(&desc, cfg, 21).expect("attach");
            loop {
                match server.poll_and_process(|req, _flat, buses, _resp| {
                    assert!(req.is_bus_mode);
                    assert_eq!(buses.inputs.len(), 2);
                    assert!(buses.inputs[0].active);
                    assert!(!buses.inputs[1].active);
                    assert_eq!(buses.outputs.len(), 2);
                    assert!(buses.outputs[0].active);
                    assert!(!buses.outputs[1].active);
                    // Copy bus 0 stereo input to bus 0 stereo output inverted.
                    for (out_ch, in_ch) in buses.outputs[0]
                        .channels
                        .iter_mut()
                        .zip(&buses.inputs[0].channels)
                    {
                        for (o, &i) in out_ch.iter_mut().zip(in_ch) {
                            *o = -i;
                        }
                    }
                    Ok(())
                }) {
                    ServerPollOutcome::Idle => server.wait_step(),
                    ServerPollOutcome::Processed => {}
                    ServerPollOutcome::Shutdown => break,
                }
            }
        });

        while !host.is_helper_attached() {
            thread::sleep(Duration::from_millis(1));
        }

        let mut buses = BusAudioBuffers {
            inputs: vec![
                crate::audio::AudioBusBuffer {
                    channels: vec![vec![0.25; 8], vec![-0.5; 8]],
                    active: true,
                },
                crate::audio::AudioBusBuffer {
                    channels: vec![vec![9.0; 8]],
                    active: false,
                },
            ],
            outputs: vec![
                crate::audio::AudioBusBuffer {
                    channels: vec![vec![0.0; 8], vec![0.0; 8]],
                    active: true,
                },
                crate::audio::AudioBusBuffer {
                    channels: vec![vec![1.0; 8]],
                    active: false,
                },
            ],
            sample_rate: 44_100.0,
            block_size: 8,
        };

        host.process_bus_audio_buffers(&mut buses, &[], &[], &mut [], &mut [], 0)
            .expect("process_bus_audio_buffers");
        assert_eq!(buses.outputs[0].channels[0], vec![-0.25; 8]);
        assert_eq!(buses.outputs[0].channels[1], vec![0.5; 8]);
        assert_eq!(buses.outputs[1].channels[0], vec![0.0; 8]);

        host.close();
        server_thread.join().unwrap();
    }
}
