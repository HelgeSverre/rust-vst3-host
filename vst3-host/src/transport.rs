//! A sample-accurate musical timeline: schedule MIDI clips and parameter-automation lanes on
//! a beat grid and drive them into a plugin block by block.
//!
//! [`Timeline`] owns a tempo (BPM) and sample rate and a sample clock. Each call to
//! [`Timeline::advance_block`] returns the events that fall in the next block as
//! sample-accurate offsets (`(event, offset)` / `(param_id, offset, value)`), then advances the
//! clock. [`Timeline::drive_block`] is the convenience that pushes those into a [`Plugin`] and
//! renders one block.
//!
//! **Timebase:** clips and lanes are authored in **beats**. Slice 1 uses a single constant
//! tempo (`bpm`); a varying tempo curve is future work, so beat↔sample conversion here is the
//! constant-tempo `samples_per_beat = sample_rate * 60 / bpm`.
//!
//! ```no_run
//! use vst3_host::{simple, transport::{Timeline, MidiClip}, midi::{MidiEvent, MidiChannel}};
//! # fn main() -> vst3_host::Result<()> {
//! let mut plugin = simple::load_plugin("/path/synth.vst3")?;
//! plugin.start_processing()?;
//!
//! let clip = MidiClip::new()
//!     .with(0.0, MidiEvent::NoteOn { channel: MidiChannel::Ch1, note: 60, velocity: 100 })
//!     .with(2.0, MidiEvent::NoteOff { channel: MidiChannel::Ch1, note: 60, velocity: 0 });
//! let mut timeline = Timeline::new(48_000.0, 120.0).with_clip(clip);
//!
//! let mut buffers = vst3_host::audio::AudioBuffers::new(0, 2, 512, 48_000.0);
//! for _ in 0..96 {
//!     timeline.drive_block(&mut plugin, &mut buffers)?;
//! }
//! # Ok(())
//! # }
//! ```

use crate::audio::AudioBuffers;
use crate::error::{Error, Result};
use crate::midi::MidiEvent;
use crate::parameters::ParameterAutomation;
use crate::plugin::{Plugin, TransportPosition};
use serde::{Deserialize, Serialize};

/// Musical time signature (`numerator / denominator`) advertised in VST3 `ProcessContext`.
///
/// VST3 hosts support positive numerators and power-of-two denominators from whole notes (`1`)
/// down to thirty-second notes (`32`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TimeSignature {
    /// Beats (or denominator units) per bar; must be strictly positive.
    pub numerator: i32,
    /// Note value per beat unit (`1`, `2`, `4`, `8`, `16`, or `32`).
    pub denominator: i32,
}

impl Default for TimeSignature {
    fn default() -> Self {
        Self {
            numerator: 4,
            denominator: 4,
        }
    }
}

impl TimeSignature {
    /// Construct and validate a time signature.
    pub fn new(numerator: i32, denominator: i32) -> Result<Self> {
        let ts = Self {
            numerator,
            denominator,
        };
        ts.validate()?;
        Ok(ts)
    }

    /// Whether `denominator` is a supported VST3 time-signature denominator (`1..=32` powers of 2).
    pub const fn is_valid_denominator(denominator: i32) -> bool {
        matches!(denominator, 1 | 2 | 4 | 8 | 16 | 32)
    }

    /// Whether both `numerator` and `denominator` are valid.
    pub const fn is_valid(self) -> bool {
        self.numerator > 0 && Self::is_valid_denominator(self.denominator)
    }

    /// Validate this time signature, returning [`Error::InvalidParameter`] if malformed.
    pub fn validate(self) -> Result<()> {
        if self.numerator <= 0 {
            return Err(Error::InvalidParameter(format!(
                "time signature numerator must be positive, got {}",
                self.numerator
            )));
        }
        if !Self::is_valid_denominator(self.denominator) {
            return Err(Error::InvalidParameter(format!(
                "time signature denominator must be one of 1, 2, 4, 8, 16, 32, got {}",
                self.denominator
            )));
        }
        Ok(())
    }

    /// Length of one bar in quarter notes (`4.0 * numerator / denominator`).
    pub fn quarter_notes_per_bar(self) -> f64 {
        4.0 * f64::from(self.numerator) / f64::from(self.denominator)
    }

    /// Start of the bar containing `project_time_music` (in quarter notes), assuming bar 0 starts
    /// at quarter note `0.0`. Handles negative preroll positions cleanly using floor division.
    pub fn bar_start_music(self, project_time_music: f64) -> f64 {
        if !(project_time_music.is_finite() && self.is_valid()) {
            return 0.0;
        }
        let qpb = self.quarter_notes_per_bar();
        (project_time_music / qpb).floor() * qpb
    }
}

/// Loop / cycle bounds in quarter notes (`cycleStartMusic` .. `cycleEndMusic`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TransportCycle {
    /// Cycle start position in quarter notes (must be finite).
    pub start_music: f64,
    /// Cycle end position in quarter notes (must be finite and `>= start_music`).
    pub end_music: f64,
}

impl TransportCycle {
    /// Construct and validate cycle bounds in quarter notes.
    pub fn new(start_music: f64, end_music: f64) -> Result<Self> {
        let cycle = Self {
            start_music,
            end_music,
        };
        cycle.validate()?;
        Ok(cycle)
    }

    /// Whether both endpoints are finite and `end_music >= start_music`.
    pub fn is_valid(self) -> bool {
        self.start_music.is_finite()
            && self.end_music.is_finite()
            && self.end_music >= self.start_music
    }

    /// Validate the cycle bounds.
    pub fn validate(self) -> Result<()> {
        if !self.start_music.is_finite() || !self.end_music.is_finite() {
            return Err(Error::InvalidParameter(
                "transport cycle bounds must be finite".into(),
            ));
        }
        if self.end_music < self.start_music {
            return Err(Error::InvalidParameter(format!(
                "transport cycle end ({}) must be >= start ({})",
                self.end_music, self.start_music
            )));
        }
        Ok(())
    }

    /// Length of the cycle in quarter notes.
    pub fn length_music(self) -> f64 {
        (self.end_music - self.start_music).max(0.0)
    }
}

/// Explicit validity flags for the optional fields in [`TransportState`].
///
/// Mirrors the `k*Valid` bits of VST3's `ProcessContext::StatesAndFlags`. A field's validity bit
/// is advertised in `ProcessContext::state` only when both its flag here is `true` and the
/// corresponding value in [`TransportState`] is present (and requested by the plugin's
/// `IProcessContextRequirements`, when declared).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TransportValidity {
    /// Advertise `kContTimeValid` for the host-maintained monotonic `continousTimeSamples`.
    pub continuous_time: bool,
    /// Advertise `kProjectTimeMusicValid` when `project_time_music` is present.
    pub project_time_music: bool,
    /// Advertise `kBarPositionValid` when `bar_position_music` is present.
    pub bar_position: bool,
    /// Advertise `kCycleValid` when `cycle` is present.
    pub cycle: bool,
    /// Advertise `kTempoValid` when `tempo` is present.
    pub tempo: bool,
    /// Advertise `kTimeSigValid` when `time_signature` is present.
    pub time_signature: bool,
    /// Advertise `kSystemTimeValid` when `system_time_ns` is present.
    pub system_time: bool,
    /// Advertise `kClockValid` when `samples_to_next_clock` is present.
    pub clock: bool,
}

impl Default for TransportValidity {
    fn default() -> Self {
        Self {
            continuous_time: true,
            project_time_music: true,
            bar_position: true,
            cycle: true,
            tempo: true,
            time_signature: true,
            system_time: false,
            clock: true,
        }
    }
}

impl TransportValidity {
    /// Validity mask with every flag cleared.
    pub const fn none() -> Self {
        Self {
            continuous_time: false,
            project_time_music: false,
            bar_position: false,
            cycle: false,
            tempo: false,
            time_signature: false,
            system_time: false,
            clock: false,
        }
    }

    /// Validity mask with every flag enabled.
    pub const fn all() -> Self {
        Self {
            continuous_time: true,
            project_time_music: true,
            bar_position: true,
            cycle: true,
            tempo: true,
            time_signature: true,
            system_time: true,
            clock: true,
        }
    }
}

/// Host-owned musical and timeline transport state mapped directly to VST3 `ProcessContext`.
///
/// Passing a `TransportState` to [`Plugin::set_transport_state`] (or
/// [`RtControl::set_transport_state`](crate::RtControl::set_transport_state)) gives the host
/// full ownership of bar position, 1/32 time signatures, cycle/loop bounds, recording/cycle
/// flags, negative preroll positions, and explicit `k*Valid` flags, while the library keeps
/// `continousTimeSamples` strictly monotonic across seeks, reverse/preroll, loop wraps, and
/// split audio blocks.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TransportState {
    /// Transport is playing (`kPlaying`).
    pub playing: bool,
    /// Transport is recording (`kRecording`).
    #[serde(default)]
    pub recording: bool,
    /// Loop/cycle playback is active (`kCycleActive`).
    #[serde(default)]
    pub cycle_active: bool,
    /// Project sample position at the start of the next block (`projectTimeSamples`).
    /// Negative values are valid and represent preroll.
    pub project_time_samples: i64,
    /// Musical position in quarter notes at the start of the next block (`projectTimeMusic`).
    #[serde(default)]
    pub project_time_music: Option<f64>,
    /// Last bar start position in quarter notes (`barPositionMusic`).
    #[serde(default)]
    pub bar_position_music: Option<f64>,
    /// Cycle/loop range in quarter notes (`cycleStartMusic` / `cycleEndMusic`).
    #[serde(default)]
    pub cycle: Option<TransportCycle>,
    /// Tempo in beats per minute (`tempo`).
    #[serde(default)]
    pub tempo: Option<f64>,
    /// Time signature (`timeSigNumerator` / `timeSigDenominator`).
    #[serde(default)]
    pub time_signature: Option<TimeSignature>,
    /// Optional host-supplied system time in nanoseconds (`systemTime`).
    #[serde(default)]
    pub system_time_ns: Option<i64>,
    /// Optional MIDI clock offset in samples (`samplesToNextClock`).
    #[serde(default)]
    pub samples_to_next_clock: Option<i32>,
    /// Explicit per-field validity mask (`k*Valid` flags).
    #[serde(default)]
    pub validity: TransportValidity,
}

impl Default for TransportState {
    fn default() -> Self {
        Self {
            playing: true,
            recording: false,
            cycle_active: false,
            project_time_samples: 0,
            project_time_music: Some(0.0),
            bar_position_music: None,
            cycle: None,
            tempo: Some(120.0),
            time_signature: Some(TimeSignature::default()),
            system_time_ns: None,
            samples_to_next_clock: None,
            validity: TransportValidity::default(),
        }
    }
}

impl TransportState {
    /// Default legacy-compatible transport state (playing, 120 BPM, 4/4, position 0).
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the `kPlaying` flag (fluent).
    pub fn with_playing(mut self, playing: bool) -> Self {
        self.playing = playing;
        self
    }

    /// Set the `kRecording` flag (fluent).
    pub fn with_recording(mut self, recording: bool) -> Self {
        self.recording = recording;
        self
    }

    /// Set the `kCycleActive` flag (fluent).
    pub fn with_cycle_active(mut self, cycle_active: bool) -> Self {
        self.cycle_active = cycle_active;
        self
    }

    /// Set `projectTimeSamples` (fluent; negative values support preroll).
    pub fn with_project_time_samples(mut self, samples: i64) -> Self {
        self.project_time_samples = samples;
        self
    }

    /// Set `projectTimeMusic` in quarter notes (fluent).
    pub fn with_project_time_music(mut self, quarter_notes: Option<f64>) -> Self {
        self.project_time_music = quarter_notes;
        self
    }

    /// Set `barPositionMusic` in quarter notes (fluent).
    pub fn with_bar_position_music(mut self, bar_position_music: Option<f64>) -> Self {
        self.bar_position_music = bar_position_music;
        self
    }

    /// Derive `bar_position_music` from `project_time_music` and `time_signature` when both are
    /// present and valid (fluent).
    pub fn with_derived_bar_position(mut self) -> Self {
        if let (Some(qn), Some(ts)) = (self.project_time_music, self.time_signature) {
            if qn.is_finite() && ts.is_valid() {
                self.bar_position_music = Some(ts.bar_start_music(qn));
            }
        }
        self
    }

    /// Set cycle/loop bounds in quarter notes (fluent).
    pub fn with_cycle(mut self, cycle: Option<TransportCycle>) -> Self {
        self.cycle = cycle;
        self
    }

    /// Set tempo in BPM (fluent).
    pub fn with_tempo(mut self, tempo: Option<f64>) -> Self {
        self.tempo = tempo;
        self
    }

    /// Set time signature (fluent).
    pub fn with_time_signature(mut self, time_signature: Option<TimeSignature>) -> Self {
        self.time_signature = time_signature;
        self
    }

    /// Set host-supplied `systemTime` in nanoseconds and update `validity.system_time` (fluent).
    pub fn with_system_time_ns(mut self, system_time_ns: Option<i64>) -> Self {
        self.system_time_ns = system_time_ns;
        self.validity.system_time = system_time_ns.is_some();
        self
    }

    /// Set `samplesToNextClock` (fluent).
    pub fn with_samples_to_next_clock(mut self, samples_to_next_clock: Option<i32>) -> Self {
        self.samples_to_next_clock = samples_to_next_clock;
        self
    }

    /// Set explicit validity flags (fluent).
    pub fn with_validity(mut self, validity: TransportValidity) -> Self {
        self.validity = validity;
        self
    }

    /// Validate all numeric and structural invariants of this transport state.
    pub fn validate(&self) -> Result<()> {
        if let Some(qn) = self.project_time_music {
            if !qn.is_finite() {
                return Err(Error::InvalidParameter(
                    "transport musical position must be finite".into(),
                ));
            }
        }
        if let Some(bar) = self.bar_position_music {
            if !bar.is_finite() {
                return Err(Error::InvalidParameter(
                    "transport bar position must be finite".into(),
                ));
            }
        }
        if let Some(cycle) = self.cycle {
            cycle.validate()?;
        }
        if let Some(bpm) = self.tempo {
            if !(bpm.is_finite() && bpm > 0.0) {
                return Err(Error::InvalidParameter(format!(
                    "tempo must be finite and positive, got {bpm}"
                )));
            }
        }
        if let Some(ts) = self.time_signature {
            ts.validate()?;
        }
        Ok(())
    }

    /// Extract the compatibility [`TransportPosition`] projection.
    pub fn position(&self) -> TransportPosition {
        TransportPosition {
            samples: self.project_time_samples,
            quarter_notes: self.project_time_music.unwrap_or(0.0),
        }
    }

    /// Update `project_time_samples` and `project_time_music` from a [`TransportPosition`],
    /// keeping `bar_position_music` aligned if it is already active.
    pub fn set_position(&mut self, position: TransportPosition) {
        self.project_time_samples = position.samples;
        self.project_time_music = Some(position.quarter_notes);
        self.validity.project_time_music = true;
        if let (Some(prev_bar), Some(ts)) = (self.bar_position_music, self.time_signature) {
            if ts.is_valid() {
                let qpb = ts.quarter_notes_per_bar();
                let bars = ((position.quarter_notes - prev_bar) / qpb).floor();
                self.bar_position_music = Some(prev_bar + bars * qpb);
            }
        }
    }
}

/// A clip of MIDI events placed at beat positions on the timeline.
#[derive(Debug, Clone, Default)]
pub struct MidiClip {
    /// `(beat, event)`, not required to be sorted — [`Timeline::advance_block`] windows by frame.
    events: Vec<(f64, MidiEvent)>,
}

impl MidiClip {
    /// An empty clip.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add an event at `beat` (fluent).
    pub fn with(mut self, beat: f64, event: MidiEvent) -> Self {
        self.events.push((beat, event));
        self
    }

    /// Add an event at `beat`.
    pub fn add(&mut self, beat: f64, event: MidiEvent) {
        self.events.push((beat, event));
    }
}

/// A parameter-automation lane: a parameter id plus its [`ParameterAutomation`] curve, whose
/// point times are interpreted in **beats** (so the lane follows the timeline's tempo).
#[derive(Debug, Clone)]
pub struct AutomationLane {
    /// Target parameter id.
    pub param_id: u32,
    /// The automation curve; point times are in beats.
    pub automation: ParameterAutomation,
    /// How many automation points to emit per block (denser = smoother, more events).
    pub points_per_block: usize,
}

impl AutomationLane {
    /// A lane targeting `param_id` driven by `automation` (point times in beats), emitting
    /// `points_per_block` points per processed block.
    pub fn new(param_id: u32, automation: ParameterAutomation, points_per_block: usize) -> Self {
        Self {
            param_id,
            automation,
            points_per_block,
        }
    }
}

/// The events a single block should deliver, as sample offsets within that block.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BlockEvents {
    /// MIDI events with their sample offset within the block, in scheduled order.
    pub midi: Vec<(MidiEvent, i32)>,
    /// Parameter changes as `(param_id, sample_offset, value)`.
    pub params: Vec<(u32, i32, f64)>,
}

/// How many frames [`Plugin::process_audio`] will render for `buffers`: the length of the first
/// channel buffer (outputs first, then inputs), falling back to `block_size` when the buffers
/// carry no channels at all. Mirrors the plugin's own derivation so the timeline windows events
/// over exactly the span the plugin advances.
fn rendered_frames(buffers: &AudioBuffers) -> usize {
    buffers
        .outputs
        .iter()
        .chain(buffers.inputs.iter())
        .map(|channel| channel.len())
        .next()
        .unwrap_or(buffers.block_size)
}

/// A sample-accurate musical timeline driving MIDI clips and automation lanes into a plugin.
#[derive(Debug, Clone)]
pub struct Timeline {
    sample_rate: f64,
    bpm: f64,
    sample_clock: u64,
    clips: Vec<MidiClip>,
    lanes: Vec<AutomationLane>,
}

impl Timeline {
    /// A timeline at `sample_rate` and constant tempo `bpm`. `bpm` must be finite and `> 0`;
    /// an invalid value falls back to `120.0` so beat↔sample conversion can't produce NaN.
    pub fn new(sample_rate: f64, bpm: f64) -> Self {
        let bpm = if bpm.is_finite() && bpm > 0.0 {
            bpm
        } else {
            120.0
        };
        Self {
            sample_rate,
            bpm,
            sample_clock: 0,
            clips: Vec::new(),
            lanes: Vec::new(),
        }
    }

    /// Add a MIDI clip (fluent).
    pub fn with_clip(mut self, clip: MidiClip) -> Self {
        self.clips.push(clip);
        self
    }

    /// Add an automation lane (fluent).
    pub fn with_lane(mut self, lane: AutomationLane) -> Self {
        self.lanes.push(lane);
        self
    }

    /// Add a MIDI clip.
    pub fn add_clip(&mut self, clip: MidiClip) {
        self.clips.push(clip);
    }

    /// Add an automation lane.
    pub fn add_lane(&mut self, lane: AutomationLane) {
        self.lanes.push(lane);
    }

    /// The current playhead position in frames since the start.
    pub fn sample_clock(&self) -> u64 {
        self.sample_clock
    }

    /// Move the playhead to `frame` (e.g. to loop or seek). Does not emit events.
    pub fn seek_frame(&mut self, frame: u64) {
        self.sample_clock = frame;
    }

    /// Samples per beat at the current constant tempo.
    pub fn samples_per_beat(&self) -> f64 {
        self.sample_rate * 60.0 / self.bpm
    }

    /// Convert a beat position to an absolute frame index.
    pub fn beat_to_frame(&self, beat: f64) -> u64 {
        (beat * self.samples_per_beat()).round().max(0.0) as u64
    }

    /// Convert an absolute frame index to a beat position.
    pub fn frame_to_beat(&self, frame: u64) -> f64 {
        frame as f64 / self.samples_per_beat()
    }

    /// Collect the events that fall in the next `frames`-sample block as sample offsets, then
    /// advance the playhead by `frames`. Clip events are windowed by frame index against the
    /// half-open block `[clock, clock + frames)`; automation lanes emit their per-block points
    /// (evaluated in the beat domain) tagged with the lane's parameter id.
    pub fn advance_block(&mut self, frames: usize) -> BlockEvents {
        let start = self.sample_clock;
        // Saturating: `seek_frame` is public and takes any `u64`, so a seek near the top of the
        // range followed by a normal block would otherwise overflow (panic in debug, wrap in
        // release — wrapping would make the window run backwards and re-fire events).
        let end = start.saturating_add(frames as u64);
        let mut out = BlockEvents::default();

        for clip in &self.clips {
            for (beat, event) in &clip.events {
                let frame = self.beat_to_frame(*beat);
                if frame >= start && frame < end {
                    out.midi.push((*event, (frame - start) as i32));
                }
            }
        }
        // Deliver scheduled events in time order so a NoteOff never precedes its NoteOn within a
        // block when two clips overlap.
        out.midi.sort_by_key(|(_, offset)| *offset);

        if frames > 0 {
            // Drive points_for_block in the beat domain: passing `samples_per_beat` as the
            // "sample rate" makes its internal `offset / rate` term read as beats, so a
            // beat-authored curve is evaluated correctly with sample-accurate offsets.
            let start_beats = self.frame_to_beat(start);
            let spb = self.samples_per_beat();
            for lane in &self.lanes {
                for (offset, value) in lane.automation.points_for_block(
                    start_beats,
                    frames,
                    spb,
                    lane.points_per_block,
                ) {
                    out.params.push((lane.param_id, offset, value));
                }
            }
        }

        self.sample_clock = end;
        out
    }

    /// Advance one block and drive it into `plugin`: schedule its MIDI and parameter changes at
    /// their sample offsets, then render `buffers`.
    ///
    /// The block length is the number of frames [`Plugin::process_audio`] will actually render
    /// — the length of `buffers`' first channel buffer, not its `block_size` field. The two are
    /// independent (both are public), and windowing by a different count than the plugin renders
    /// would slip the timeline clock against the plugin's transport by the difference every block.
    pub fn drive_block(&mut self, plugin: &mut Plugin, buffers: &mut AudioBuffers) -> Result<()> {
        let frames = rendered_frames(buffers);
        let samples = i64::try_from(self.sample_clock).map_err(|_| {
            crate::Error::InvalidParameter("timeline position exceeds VST3 sample range".into())
        })?;
        plugin.set_tempo(self.bpm)?;
        plugin.set_transport_position(crate::plugin::TransportPosition {
            samples,
            quarter_notes: self.frame_to_beat(self.sample_clock),
        })?;
        let events = self.advance_block(frames);
        for (event, offset) in events.midi {
            plugin.send_midi_event_at(event, offset)?;
        }
        for (id, offset, value) in events.params {
            plugin.set_parameter_at(id, value, offset)?;
        }
        plugin.process_audio(buffers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `seek_frame` is public and takes any `u64`, so the block window must not overflow: a panic
    /// in debug, and in release a wrapped `end` that runs the window backwards and re-fires events.
    #[test]
    fn advance_block_near_the_end_of_the_clock_does_not_overflow() {
        let mut t = Timeline::new(48_000.0, 120.0);
        t.seek_frame(u64::MAX);
        let _ = t.advance_block(1);
        let _ = t.advance_block(4096);
    }

    /// `AudioBuffers`' fields are public, so `block_size` can disagree with the channel buffers
    /// the plugin actually renders. `drive_block` must window by the latter, or the timeline
    /// clock and the plugin's transport drift apart by the difference every block.
    #[test]
    fn rendered_frames_follows_the_channel_buffers_not_block_size() {
        let mut buffers = AudioBuffers::new(0, 2, 512, 48_000.0);
        assert_eq!(rendered_frames(&buffers), 512);

        // A caller (or a resizing bridge) hands over shorter channel buffers than `block_size`.
        for channel in &mut buffers.outputs {
            channel.resize(128, 0.0);
        }
        assert_eq!(rendered_frames(&buffers), 128);

        // Input-only buffers fall through to the input channels.
        let mut input_only = AudioBuffers::new(1, 0, 512, 48_000.0);
        input_only.inputs[0].resize(64, 0.0);
        assert_eq!(rendered_frames(&input_only), 64);

        // No channels at all: nothing to measure, so `block_size` is the only answer.
        let empty = AudioBuffers::new(0, 0, 256, 48_000.0);
        assert_eq!(rendered_frames(&empty), 256);
    }

    use crate::midi::MidiChannel;

    fn note_on(n: u8) -> MidiEvent {
        MidiEvent::NoteOn {
            channel: MidiChannel::Ch1,
            note: n,
            velocity: 100,
        }
    }
    fn note_off(n: u8) -> MidiEvent {
        MidiEvent::NoteOff {
            channel: MidiChannel::Ch1,
            note: n,
            velocity: 0,
        }
    }

    #[test]
    fn beat_frame_round_trip_at_120_and_140_bpm() {
        // 120 bpm @ 48k: 1 beat = 0.5s = 24000 frames.
        let t = Timeline::new(48_000.0, 120.0);
        assert_eq!(t.beat_to_frame(0.0), 0);
        assert_eq!(t.beat_to_frame(1.0), 24_000);
        assert_eq!(t.beat_to_frame(0.5), 12_000);
        assert_eq!(t.frame_to_beat(24_000), 1.0);

        // 140 bpm @ 48k: 1 beat = 60/140 s ≈ 20571.43 frames → rounds to 20571.
        let t = Timeline::new(48_000.0, 140.0);
        assert_eq!(t.beat_to_frame(1.0), 20_571);
    }

    #[test]
    fn invalid_bpm_falls_back_to_120() {
        for bad in [0.0, -10.0, f64::NAN, f64::INFINITY] {
            let t = Timeline::new(48_000.0, bad);
            assert_eq!(
                t.beat_to_frame(1.0),
                24_000,
                "bpm {bad} should fall back to 120"
            );
        }
    }

    #[test]
    fn slices_clip_and_lane_into_block_offsets() {
        // 120 bpm @ 48k. NoteOn @ beat 0 (frame 0); NoteOff @ beat 0.02 (=0.01s=480 frames).
        let clip = MidiClip::new()
            .with(0.0, note_on(60))
            .with(0.02, note_off(60));
        let lane = AutomationLane::new(
            7,
            ParameterAutomation::new()
                .add_point(0.0, 0.0)
                .add_point(4.0, 1.0),
            1,
        );
        let mut t = Timeline::new(48_000.0, 120.0)
            .with_clip(clip)
            .with_lane(lane);

        // Block 0: [0, 512). NoteOn @ offset 0, NoteOff @ offset 480; one lane point @ offset 0.
        let b0 = t.advance_block(512);
        assert_eq!(b0.midi, vec![(note_on(60), 0), (note_off(60), 480)]);
        assert_eq!(b0.params.len(), 1);
        assert_eq!(b0.params[0].0, 7);
        assert_eq!(b0.params[0].1, 0);
        assert_eq!(t.sample_clock(), 512);

        // Block 1: [512, 1024). No MIDI (both events were before 512); lane still emits a point.
        let b1 = t.advance_block(512);
        assert!(b1.midi.is_empty());
        assert_eq!(b1.params.len(), 1);
        assert_eq!(t.sample_clock(), 1024);
    }

    #[test]
    fn event_on_block_boundary_lands_in_the_next_block() {
        // An event whose frame index == clock + frames must fall in the NEXT block (the window
        // is half-open `[clock, clock + frames)`), guarding the off-by-one.
        // 120 bpm @ 48k: beat 0.0213333.. → frame 512 exactly.
        let boundary_beat = 512.0 / (48_000.0 * 60.0 / 120.0);
        let clip = MidiClip::new().with(boundary_beat, note_on(60));
        let mut t = Timeline::new(48_000.0, 120.0).with_clip(clip);

        let b0 = t.advance_block(512); // [0, 512)
        assert!(b0.midi.is_empty(), "frame 512 must not be in block [0,512)");
        let b1 = t.advance_block(512); // [512, 1024)
        assert_eq!(
            b1.midi,
            vec![(note_on(60), 0)],
            "lands at offset 0 of the next block"
        );
    }

    #[test]
    fn time_signature_supports_denominators_up_to_32_and_bar_math() {
        for den in [1, 2, 4, 8, 16, 32] {
            let ts = TimeSignature::new(5, den).expect("valid denominator");
            assert!(ts.is_valid());
            assert_eq!(ts.quarter_notes_per_bar(), 4.0 * 5.0 / f64::from(den));
        }
        // 7/32 => 7 * 4 / 32 = 0.875 quarter notes per bar.
        let ts32 = TimeSignature::new(7, 32).unwrap();
        assert!((ts32.quarter_notes_per_bar() - 0.875).abs() < 1e-12);
        assert!((ts32.bar_start_music(0.5) - 0.0).abs() < 1e-12);
        assert!((ts32.bar_start_music(1.0) - 0.875).abs() < 1e-12);
        // Negative preroll bar starts floor toward -infinity.
        let ts44 = TimeSignature::new(4, 4).unwrap();
        assert_eq!(ts44.bar_start_music(-0.5), -4.0);
        assert_eq!(ts44.bar_start_music(-4.0), -4.0);
        assert_eq!(ts44.bar_start_music(-4.1), -8.0);

        for (num, den) in [(0, 4), (-3, 4), (4, 0), (4, 3), (4, 64), (4, -8)] {
            assert!(
                TimeSignature::new(num, den).is_err(),
                "{num}/{den} must be rejected"
            );
        }
    }

    #[test]
    fn transport_cycle_and_state_validation_and_serde_round_trip() {
        let cycle = TransportCycle::new(4.0, 12.0).expect("valid cycle");
        assert_eq!(cycle.length_music(), 8.0);
        assert!(TransportCycle::new(8.0, 4.0).is_err());
        assert!(TransportCycle::new(f64::NAN, 4.0).is_err());
        assert!(TransportCycle::new(0.0, f64::INFINITY).is_err());

        let state = TransportState::new()
            .with_playing(true)
            .with_recording(true)
            .with_cycle_active(true)
            .with_project_time_samples(-512)
            .with_project_time_music(Some(-0.25))
            .with_time_signature(Some(TimeSignature::new(5, 32).unwrap()))
            .with_derived_bar_position()
            .with_cycle(Some(cycle))
            .with_tempo(Some(132.5))
            .with_system_time_ns(Some(1_000_000))
            .with_samples_to_next_clock(Some(42));
        state.validate().expect("valid state");
        // In 5/32 (0.625 qn/bar), -0.25 qn is in bar starting at -0.625.
        assert!((state.bar_position_music.unwrap() - (-0.625)).abs() < 1e-12);

        let json = serde_json::to_string(&state).expect("serialize");
        let decoded: TransportState = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(decoded, state);

        // Invalid states are rejected cleanly.
        assert!(TransportState::new()
            .with_project_time_music(Some(f64::NAN))
            .validate()
            .is_err());
        assert!(TransportState::new()
            .with_bar_position_music(Some(f64::INFINITY))
            .validate()
            .is_err());
        assert!(TransportState::new()
            .with_tempo(Some(0.0))
            .validate()
            .is_err());
        assert!(TransportState::new()
            .with_time_signature(Some(TimeSignature {
                numerator: 4,
                denominator: 64,
            }))
            .validate()
            .is_err());

        // Exact boundary & validity guards pinned for mutation coverage:
        assert!(TimeSignature {
            numerator: 1,
            denominator: 4,
        }
        .is_valid());
        assert!(!TimeSignature {
            numerator: 0,
            denominator: 4,
        }
        .is_valid());
        assert!(!TimeSignature {
            numerator: 4,
            denominator: 3,
        }
        .is_valid());

        // bar_start_music returns 0.0 for non-finite input or invalid time signature.
        let valid_ts = TimeSignature::new(4, 4).unwrap();
        assert_eq!(valid_ts.bar_start_music(f64::NAN), 0.0);
        assert_eq!(
            TimeSignature {
                numerator: 0,
                denominator: 4,
            }
            .bar_start_music(8.0),
            0.0
        );
        assert_eq!(
            TimeSignature {
                numerator: 4,
                denominator: 3,
            }
            .bar_start_music(8.0),
            0.0
        );

        // Zero-length cycle (`start == end`) is valid per `TransportCycle`'s `>= start_music`
        // contract, while inverted cycles (`end < start`) are rejected.
        let zero_cycle = TransportCycle::new(4.0, 4.0).expect("zero-length cycle is valid");
        assert_eq!(zero_cycle.length_music(), 0.0);

        // with_derived_bar_position leaves bar_position_music untouched when music pos is
        // missing/non-finite or time signature is missing/invalid.
        let no_music = TransportState::new()
            .with_bar_position_music(Some(99.0))
            .with_project_time_music(None)
            .with_time_signature(Some(valid_ts))
            .with_derived_bar_position();
        assert_eq!(no_music.bar_position_music, Some(99.0));

        let nan_music = TransportState::new()
            .with_bar_position_music(Some(99.0))
            .with_project_time_music(Some(f64::NAN))
            .with_time_signature(Some(valid_ts))
            .with_derived_bar_position();
        assert_eq!(nan_music.bar_position_music, Some(99.0));

        let no_sig = TransportState::new()
            .with_bar_position_music(Some(99.0))
            .with_project_time_music(Some(4.0))
            .with_time_signature(None)
            .with_derived_bar_position();
        assert_eq!(no_sig.bar_position_music, Some(99.0));

        let bad_sig = TransportState::new()
            .with_bar_position_music(Some(99.0))
            .with_project_time_music(Some(4.0))
            .with_time_signature(Some(TimeSignature {
                numerator: 0,
                denominator: 4,
            }))
            .with_derived_bar_position();
        assert_eq!(bad_sig.bar_position_music, Some(99.0));
    }
}
