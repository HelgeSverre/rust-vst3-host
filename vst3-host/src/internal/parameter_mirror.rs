//! Bounded, lock-free latest-value parameter mirror.
//!
//! Separates editor edits, processor output feedback, and post-restore preset refreshes into
//! independent fixed-capacity coalescing lanes ordered by `(restore_revision, generation)`.
//! Per-consumer dirty bits live in compact `[AtomicU64]` bitsets gated by a lane-level
//! `dirty_consumers: AtomicU8`, so idle audio-thread drains cost a single atomic byte load
//! and active drains visit only dirty slots via `trailing_zeros()`.

use crate::parameters::{ParameterFeedbackSource, ParameterMirrorEntry, ParameterMirrorStats};
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering};

const DEFAULT_MIRROR_CAPACITY: usize = 512;
const MAX_MIRROR_CAPACITY: usize = 8192;

const MIRROR_SLOT_EMPTY: u8 = 0;
const MIRROR_SLOT_CLAIMING: u8 = 1;
const MIRROR_SLOT_OCCUPIED: u8 = 2;

const MIRROR_CONSUMER_CONTROLLER: u8 = 1 << 0;
const MIRROR_CONSUMER_OBSERVER: u8 = 1 << 1;
const MIRROR_CONSUMER_LEGACY: u8 = 1 << 2;
const MIRROR_CONSUMER_DSP: u8 = 1 << 3;
const MIRROR_CONSUMER_COUNT: usize = 4;

#[repr(align(64))]
struct MirrorSlot {
    state: AtomicU8,
    id: AtomicU32,
    /// Per-slot seqlock counter: odd while a writer updates fields, even when stable.
    seq: AtomicU64,
    value_bits: AtomicU64,
    restore_revision: AtomicU64,
    generation: AtomicU64,
}

impl MirrorSlot {
    fn new() -> Self {
        Self {
            state: AtomicU8::new(MIRROR_SLOT_EMPTY),
            id: AtomicU32::new(0),
            seq: AtomicU64::new(0),
            value_bits: AtomicU64::new(0),
            restore_revision: AtomicU64::new(0),
            generation: AtomicU64::new(0),
        }
    }

    fn write(&self, value: f64, restore_revision: u64, generation: u64) -> bool {
        let mut s = self.seq.load(Ordering::Acquire);
        loop {
            if s & 1 != 0 {
                std::hint::spin_loop();
                s = self.seq.load(Ordering::Acquire);
                continue;
            }
            match self
                .seq
                .compare_exchange_weak(s, s + 1, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => break,
                Err(actual) => s = actual,
            }
        }
        let cur_rev = self.restore_revision.load(Ordering::Relaxed);
        let cur_gen = self.generation.load(Ordering::Relaxed);
        let accepted =
            restore_revision > cur_rev || (restore_revision == cur_rev && generation >= cur_gen);
        if accepted {
            self.value_bits.store(value.to_bits(), Ordering::Relaxed);
            self.restore_revision
                .store(restore_revision, Ordering::Relaxed);
            self.generation.store(generation, Ordering::Relaxed);
        }
        self.seq.store(s + 2, Ordering::Release);
        accepted
    }

    fn read(&self) -> Option<(u32, f64, u64, u64)> {
        if self.state.load(Ordering::Acquire) != MIRROR_SLOT_OCCUPIED {
            return None;
        }
        let id = self.id.load(Ordering::Relaxed);
        loop {
            let s1 = self.seq.load(Ordering::Acquire);
            if s1 & 1 != 0 {
                std::hint::spin_loop();
                continue;
            }
            let value_bits = self.value_bits.load(Ordering::Relaxed);
            let rev = self.restore_revision.load(Ordering::Relaxed);
            let gen = self.generation.load(Ordering::Relaxed);
            std::sync::atomic::fence(Ordering::Acquire);
            let s2 = self.seq.load(Ordering::Acquire);
            if s1 == s2 {
                if rev == 0 {
                    return None;
                }
                return Some((id, f64::from_bits(value_bits), rev, gen));
            }
            std::hint::spin_loop();
        }
    }
}

/// Fixed-capacity, lock-free, allocation-free coalescing table mapping `ParamID` -> latest value.
struct LatestValueLane {
    slots: Box<[MirrorSlot]>,
    dirty_consumers: AtomicU8,
    dirty_words: [Box<[AtomicU64]>; MIRROR_CONSUMER_COUNT],
    overflows: AtomicU64,
}

impl LatestValueLane {
    fn new(capacity: usize) -> Self {
        let len = if capacity == 0 {
            0
        } else {
            capacity.next_power_of_two()
        };
        let slots = (0..len)
            .map(|_| MirrorSlot::new())
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let word_count = len.div_ceil(64);
        let dirty_words = std::array::from_fn(|_| {
            (0..word_count)
                .map(|_| AtomicU64::new(0))
                .collect::<Vec<_>>()
                .into_boxed_slice()
        });
        Self {
            slots,
            dirty_consumers: AtomicU8::new(0),
            dirty_words,
            overflows: AtomicU64::new(0),
        }
    }

    #[inline]
    fn start_index(&self, id: u32) -> usize {
        ((id.wrapping_mul(0x9E37_79B9)) as usize) & (self.slots.len() - 1)
    }

    #[inline]
    fn mark_dirty(&self, slot_idx: usize, consumers: u8) {
        if consumers == 0 {
            return;
        }
        let word_idx = slot_idx >> 6;
        let bit = 1u64 << (slot_idx & 63);
        let mut mask = consumers;
        while mask != 0 {
            let consumer_idx = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            if let Some(word) = self
                .dirty_words
                .get(consumer_idx)
                .and_then(|words| words.get(word_idx))
            {
                word.fetch_or(bit, Ordering::Release);
            }
        }
        self.dirty_consumers.fetch_or(consumers, Ordering::Release);
    }

    fn record(
        &self,
        id: u32,
        value: f64,
        restore_revision: u64,
        generation: u64,
        consumers: u8,
    ) -> bool {
        let len = self.slots.len();
        if len == 0 {
            self.overflows.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let start = self.start_index(id);
        let mask = len - 1;
        let mut step = 0;
        while step < len {
            let slot_idx = (start + step) & mask;
            let slot = &self.slots[slot_idx];
            match slot.state.load(Ordering::Acquire) {
                MIRROR_SLOT_OCCUPIED => {
                    if slot.id.load(Ordering::Relaxed) == id {
                        let accepted = slot.write(value, restore_revision, generation);
                        if accepted {
                            self.mark_dirty(slot_idx, consumers);
                        }
                        return accepted;
                    }
                    step += 1;
                }
                MIRROR_SLOT_CLAIMING => {
                    std::hint::spin_loop();
                }
                _ => {
                    if slot
                        .state
                        .compare_exchange(
                            MIRROR_SLOT_EMPTY,
                            MIRROR_SLOT_CLAIMING,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        slot.id.store(id, Ordering::Relaxed);
                        slot.state.store(MIRROR_SLOT_OCCUPIED, Ordering::Release);
                        let accepted = slot.write(value, restore_revision, generation);
                        if accepted {
                            self.mark_dirty(slot_idx, consumers);
                        }
                        return accepted;
                    }
                }
            }
        }
        self.overflows.fetch_add(1, Ordering::Relaxed);
        false
    }

    fn read(&self, id: u32, min_revision: u64) -> Option<(f64, u64, u64)> {
        let len = self.slots.len();
        if len == 0 {
            return None;
        }
        let start = self.start_index(id);
        let mask = len - 1;
        let mut step = 0;
        while step < len {
            let slot = &self.slots[(start + step) & mask];
            match slot.state.load(Ordering::Acquire) {
                MIRROR_SLOT_EMPTY => return None,
                MIRROR_SLOT_CLAIMING => std::hint::spin_loop(),
                _ => {
                    if slot.id.load(Ordering::Relaxed) == id {
                        let (_, value, rev, gen) = slot.read()?;
                        return (rev >= min_revision).then_some((value, rev, gen));
                    }
                    step += 1;
                }
            }
        }
        None
    }

    fn drain_for_consumer(
        &self,
        consumer_bit: u8,
        min_revision: u64,
        mut f: impl FnMut(u32, f64, u64, u64),
    ) -> usize {
        if self.dirty_consumers.load(Ordering::Acquire) & consumer_bit == 0 {
            return 0;
        }
        let prev = self
            .dirty_consumers
            .fetch_and(!consumer_bit, Ordering::AcqRel);
        if prev & consumer_bit == 0 {
            return 0;
        }
        let consumer_idx = consumer_bit.trailing_zeros() as usize;
        let Some(words) = self.dirty_words.get(consumer_idx) else {
            return 0;
        };
        let mut drained = 0;
        for (word_idx, word) in words.iter().enumerate() {
            if word.load(Ordering::Relaxed) == 0 {
                continue;
            }
            let mut bits = word.swap(0, Ordering::AcqRel);
            let base = word_idx << 6;
            while bits != 0 {
                let tz = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                if let Some(slot) = self.slots.get(base + tz) {
                    if let Some((id, value, rev, gen)) = slot.read() {
                        if rev >= min_revision {
                            f(id, value, rev, gen);
                            drained += 1;
                        }
                    }
                }
            }
        }
        drained
    }

    fn overflows(&self) -> u64 {
        self.overflows.load(Ordering::Relaxed)
    }
}

/// Bounded, lock-free latest-value parameter mirror separating editor edits, processor output
/// feedback, and post-restore preset refreshes with revision and generation ordering.
pub(crate) struct ParameterMirror {
    restore_revision: AtomicU64,
    generation: AtomicU64,
    stale_writes_discarded: AtomicU64,
    editor: LatestValueLane,
    processor_output: LatestValueLane,
    preset_refresh: LatestValueLane,
    /// Tracks latest editor + host input generation per parameter so a stale preset refresh
    /// cannot overwrite newer input.
    latest_input: LatestValueLane,
}

impl Default for ParameterMirror {
    fn default() -> Self {
        Self::new(DEFAULT_MIRROR_CAPACITY)
    }
}

impl ParameterMirror {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            restore_revision: AtomicU64::new(1),
            generation: AtomicU64::new(0),
            stale_writes_discarded: AtomicU64::new(0),
            editor: LatestValueLane::new(capacity),
            processor_output: LatestValueLane::new(capacity),
            preset_refresh: LatestValueLane::new(capacity),
            latest_input: LatestValueLane::new(capacity),
        }
    }

    pub(crate) fn for_parameter_count(param_count: usize) -> Self {
        let target = param_count
            .saturating_mul(2)
            .clamp(DEFAULT_MIRROR_CAPACITY, MAX_MIRROR_CAPACITY);
        Self::new(target)
    }

    pub(crate) fn restore_revision(&self) -> u64 {
        self.restore_revision.load(Ordering::Acquire)
    }

    pub(crate) fn advance_restore_revision(&self) -> u64 {
        self.restore_revision.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub(crate) fn count_stale_discard(&self) {
        self.stale_writes_discarded.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn next_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub(crate) fn begin_refresh(&self) -> (u64, u64) {
        let rev = self.restore_revision();
        let gen = self.next_generation();
        (rev, gen)
    }

    pub(crate) fn record_editor_edit(&self, id: u32, value: f64) -> bool {
        let rev = self.restore_revision();
        self.record_editor_edit_at_revision(id, value, rev)
    }

    pub(crate) fn record_editor_edit_at_revision(&self, id: u32, value: f64, rev: u64) -> bool {
        if rev < self.restore_revision() {
            self.count_stale_discard();
            return false;
        }
        let gen = self.next_generation();
        let _ = self.latest_input.record(id, value, rev, gen, 0);
        self.editor.record(
            id,
            value,
            rev,
            gen,
            MIRROR_CONSUMER_OBSERVER | MIRROR_CONSUMER_DSP,
        )
    }

    pub(crate) fn record_host_input(&self, id: u32, value: f64) -> bool {
        let rev = self.restore_revision();
        let gen = self.next_generation();
        self.latest_input.record(id, value, rev, gen, 0)
    }

    pub(crate) fn record_processor_output(&self, id: u32, value: f64, rev: u64) -> bool {
        if rev < self.restore_revision() {
            self.count_stale_discard();
            return false;
        }
        let gen = self.next_generation();
        self.processor_output.record(
            id,
            value,
            rev,
            gen,
            MIRROR_CONSUMER_CONTROLLER | MIRROR_CONSUMER_OBSERVER | MIRROR_CONSUMER_LEGACY,
        )
    }

    pub(crate) fn record_preset_refresh(
        &self,
        id: u32,
        value: f64,
        refresh_rev: u64,
        refresh_gen: u64,
    ) -> bool {
        let current_rev = self.restore_revision();
        if refresh_rev != current_rev {
            self.count_stale_discard();
            return false;
        }
        if let Some((_, input_rev, input_gen)) = self.latest_input.read(id, refresh_rev) {
            if input_rev == refresh_rev && input_gen > refresh_gen {
                self.count_stale_discard();
                return false;
            }
        }
        self.preset_refresh.record(
            id,
            value,
            refresh_rev,
            refresh_gen,
            MIRROR_CONSUMER_OBSERVER,
        )
    }

    pub(crate) fn drain_processor_output_for_controller(
        &self,
        min_revision: u64,
        mut f: impl FnMut(u32, f64),
    ) -> usize {
        self.processor_output.drain_for_consumer(
            MIRROR_CONSUMER_CONTROLLER,
            min_revision,
            |id, value, _, _| {
                f(id, value);
            },
        )
    }

    pub(crate) fn drain_processor_output_for_observer(&self) -> Vec<(u32, f64)> {
        let min_rev = self.restore_revision();
        let mut out = Vec::new();
        self.processor_output.drain_for_consumer(
            MIRROR_CONSUMER_OBSERVER,
            min_rev,
            |id, value, _, _| out.push((id, value)),
        );
        out
    }

    pub(crate) fn drain_processor_output_for_legacy(&self) -> Vec<(u32, f64)> {
        let min_rev = self.restore_revision();
        let mut out = Vec::new();
        self.processor_output.drain_for_consumer(
            MIRROR_CONSUMER_LEGACY,
            min_rev,
            |id, value, _, _| out.push((id, value)),
        );
        out
    }

    pub(crate) fn drain_editor_for_dsp(
        &self,
        min_revision: u64,
        mut f: impl FnMut(u32, f64),
    ) -> usize {
        self.editor
            .drain_for_consumer(MIRROR_CONSUMER_DSP, min_revision, |id, value, _, _| {
                f(id, value);
            })
    }

    pub(crate) fn drain_source(
        &self,
        source: ParameterFeedbackSource,
    ) -> Vec<ParameterMirrorEntry> {
        let min_rev = self.restore_revision();
        let lane = match source {
            ParameterFeedbackSource::Editor => &self.editor,
            ParameterFeedbackSource::ProcessorOutput => &self.processor_output,
            ParameterFeedbackSource::PresetRefresh => &self.preset_refresh,
        };
        let mut out = Vec::new();
        lane.drain_for_consumer(
            MIRROR_CONSUMER_OBSERVER,
            min_rev,
            |id, value, restore_revision, generation| {
                if source == ParameterFeedbackSource::PresetRefresh {
                    if let Some((_, input_rev, input_gen)) =
                        self.latest_input.read(id, restore_revision)
                    {
                        if input_rev == restore_revision && input_gen > generation {
                            self.count_stale_discard();
                            return;
                        }
                    }
                }
                out.push(ParameterMirrorEntry {
                    id,
                    value,
                    source,
                    restore_revision,
                    generation,
                });
            },
        );
        out
    }

    pub(crate) fn latest_for(
        &self,
        source: ParameterFeedbackSource,
        id: u32,
    ) -> Option<ParameterMirrorEntry> {
        let min_rev = self.restore_revision();
        let lane = match source {
            ParameterFeedbackSource::Editor => &self.editor,
            ParameterFeedbackSource::ProcessorOutput => &self.processor_output,
            ParameterFeedbackSource::PresetRefresh => &self.preset_refresh,
        };
        let (value, restore_revision, generation) = lane.read(id, min_rev)?;
        if source == ParameterFeedbackSource::PresetRefresh {
            if let Some((_, input_rev, input_gen)) = self.latest_input.read(id, restore_revision) {
                if input_rev == restore_revision && input_gen > generation {
                    return None;
                }
            }
        }
        Some(ParameterMirrorEntry {
            id,
            value,
            source,
            restore_revision,
            generation,
        })
    }

    pub(crate) fn latest(&self, id: u32) -> Option<ParameterMirrorEntry> {
        let candidates = [
            self.latest_for(ParameterFeedbackSource::Editor, id),
            self.latest_for(ParameterFeedbackSource::ProcessorOutput, id),
            self.latest_for(ParameterFeedbackSource::PresetRefresh, id),
        ];
        candidates
            .into_iter()
            .flatten()
            .max_by_key(|entry| (entry.restore_revision, entry.generation))
    }

    pub(crate) fn stats(&self) -> ParameterMirrorStats {
        ParameterMirrorStats {
            restore_revision: self.restore_revision(),
            generation: self.generation.load(Ordering::Acquire),
            editor_overflows: self.editor.overflows(),
            processor_output_overflows: self.processor_output.overflows(),
            preset_refresh_overflows: self.preset_refresh.overflows(),
            stale_writes_discarded: self.stale_writes_discarded.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parameter_mirror_preset_refresh_loses_to_delayed_host_input() {
        let mirror = ParameterMirror::new(64);
        let (refresh_rev, refresh_gen) = mirror.begin_refresh();
        let host_gen = mirror.next_generation();
        assert!(host_gen > refresh_gen);
        assert!(mirror.record_preset_refresh(7, 0.2, refresh_rev, refresh_gen));
        // Simulate a preempted audio thread finishing its newer host input write after refresh.
        assert!(mirror.latest_input.record(7, 0.8, refresh_rev, host_gen, 0));

        assert_eq!(
            mirror.latest_for(ParameterFeedbackSource::PresetRefresh, 7),
            None,
            "stale preset refresh must be filtered out once newer host input lands"
        );
        assert!(
            mirror
                .drain_source(ParameterFeedbackSource::PresetRefresh)
                .is_empty(),
            "draining PresetRefresh must discard entries superseded by newer host input"
        );
    }

    #[test]
    fn dirty_bitset_coalesces_updates_and_isolates_independent_consumers() {
        let mirror = ParameterMirror::new(128);
        assert_eq!(mirror.drain_editor_for_dsp(1, |_, _| {}), 0);

        assert!(mirror.record_editor_edit(42, 0.25));
        assert!(mirror.record_editor_edit(42, 0.75));
        assert!(mirror.record_editor_edit(99, 0.5));

        let mut dsp = Vec::new();
        assert_eq!(
            mirror.drain_editor_for_dsp(1, |id, val| dsp.push((id, val))),
            2
        );
        dsp.sort_by_key(|(id, _)| *id);
        assert_eq!(dsp, vec![(42, 0.75), (99, 0.5)]);
        // Second drain is O(1) idle and yields nothing.
        assert_eq!(mirror.drain_editor_for_dsp(1, |_, _| {}), 0);

        // Observer consumer still independently receives both coalesced entries.
        let mut obs = mirror.drain_source(ParameterFeedbackSource::Editor);
        obs.sort_by_key(|e| e.id);
        assert_eq!(obs.len(), 2);
        assert_eq!((obs[0].id, obs[0].value), (42, 0.75));
        assert_eq!((obs[1].id, obs[1].value), (99, 0.5));
        assert!(mirror
            .drain_source(ParameterFeedbackSource::Editor)
            .is_empty());
    }

    #[test]
    fn zero_capacity_lane_records_overflows_cleanly() {
        let mirror = ParameterMirror::new(0);
        assert!(!mirror.record_editor_edit(1, 0.5));
        assert!(!mirror.record_processor_output(1, 0.5, 1));
        assert_eq!(mirror.stats().editor_overflows, 1);
        assert_eq!(mirror.stats().processor_output_overflows, 1);
        assert_eq!(mirror.latest(1), None);
    }
}
