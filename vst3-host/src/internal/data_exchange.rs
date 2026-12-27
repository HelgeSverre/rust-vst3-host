//! Bounded host implementation of VST3's realtime data-exchange API.
//!
//! # Thread ownership
//!
//! - **Control / UI thread** (the thread that constructed [`DataExchangeState`]): owns
//!   `open_queue`, `close_queue`, foreground block delivery ([`DataExchangeState::service_foreground`],
//!   [`DataExchangeState::take_blocks`]), [`DataExchangeState::flush`], and
//!   [`DataExchangeState::shutdown`].
//! - **Realtime audio thread** (inside `IAudioProcessor::process`, while active and in-process):
//!   owns `lock_block` and `free_block`. Both are wait-free and allocation-free, reading only
//!   atomic queue pointers whose targets remain pinned while `active` is `true`.
//! - **Background dispatcher thread** (`vst3-data-exchange`, lazily spawned when a queue requests
//!   background dispatch): delivers blocks for background queues only. It is explicitly stopped
//!   and joined in [`DataExchangeState::shutdown`] before the plugin module is dropped or unloaded.
//!
//! Lifecycle locks are never held across plugin callbacks (`queueOpened`, `queueClosed`,
//! `onDataExchangeBlocksReceived`), so foreground and background queues dispatch independently
//! and callbacks may safely re-enter the host (for example closing a queue).

use crossbeam_queue::ArrayQueue;
use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::collections::VecDeque;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::thread::{self, JoinHandle, Thread, ThreadId};
use vst3::{ComPtr, Steinberg::Vst::*, Steinberg::*};

use crate::plugin::DataExchangeBlock as OwnedDataExchangeBlock;

const MAX_QUEUES: usize = 32;
const QUEUE_INDEX_BITS: u32 = 5;
const MAX_BLOCK_SIZE: usize = 16 * 1024 * 1024;
const MAX_BLOCKS_PER_QUEUE: usize = 256;
const MAX_TOTAL_QUEUE_BYTES: usize = 256 * 1024 * 1024;
const MAX_SNAPSHOT_BLOCKS: usize = 1024;
const MAX_SNAPSHOT_BYTES: usize = 64 * 1024 * 1024;

/// Maximum number of foreground blocks delivered during one ordinary UI/control tick.
///
/// Bounding per-tick work prevents a chatty processor from starving the UI thread while still
/// keeping meters and editor displays responsive. Any remaining blocks stay queued for the next
/// tick (or are drained completely by [`DataExchangeState::flush`]).
pub(crate) const MAX_FOREGROUND_BLOCKS_PER_TICK: usize = 64;

const BLOCK_AVAILABLE: u8 = 0;
const BLOCK_LOCKED: u8 = 1;
const BLOCK_PENDING: u8 = 2;

struct AlignedBlock {
    ptr: NonNull<u8>,
    layout: Layout,
    state: AtomicU8,
}

// SAFETY: `AlignedBlock` owns its heap allocation exclusively; concurrent access to individual
// blocks is mediated by the atomic `state` transitions and lock-free `available`/`pending` queues.
unsafe impl Send for AlignedBlock {}
unsafe impl Sync for AlignedBlock {}

impl AlignedBlock {
    fn new(size: usize, alignment: usize) -> Option<Self> {
        if size == 0 {
            return None;
        }
        let layout = Layout::from_size_align(size, alignment).ok()?;
        // SAFETY: `size > 0` and `layout` is valid.
        let ptr = NonNull::new(unsafe { alloc_zeroed(layout) })?;
        Some(Self {
            ptr,
            layout,
            state: AtomicU8::new(BLOCK_AVAILABLE),
        })
    }
}

impl Drop for AlignedBlock {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` was allocated with `alloc_zeroed(self.layout)` in `AlignedBlock::new`.
        unsafe { dealloc(self.ptr.as_ptr(), self.layout) };
    }
}

struct ExchangeQueue {
    id: u32,
    user_context_id: u32,
    block_size: usize,
    total_bytes: usize,
    background: bool,
    closed: AtomicBool,
    blocks: Box<[AlignedBlock]>,
    available: ArrayQueue<u32>,
    pending: ArrayQueue<u32>,
    /// Count of active non-realtime dispatch leases on this queue, paired with a condvar so
    /// `close_queue` can wait for an in-flight background callback before calling `queueClosed`
    /// and detect reentrant foreground closes without deadlocking.
    dispatch_sync: (Mutex<usize>, Condvar),
}

impl ExchangeQueue {
    fn new(
        id: u32,
        user_context_id: u32,
        block_size: usize,
        num_blocks: usize,
        alignment: usize,
        background: bool,
    ) -> Option<Self> {
        let mut blocks = Vec::with_capacity(num_blocks);
        for _ in 0..num_blocks {
            blocks.push(AlignedBlock::new(block_size, alignment)?);
        }
        let available = ArrayQueue::new(num_blocks);
        for id in 0..num_blocks as u32 {
            available.push(id).ok()?;
        }
        Some(Self {
            id,
            user_context_id,
            block_size,
            total_bytes: block_size.checked_mul(num_blocks)?,
            background,
            closed: AtomicBool::new(false),
            blocks: blocks.into_boxed_slice(),
            available,
            pending: ArrayQueue::new(num_blocks),
            dispatch_sync: (Mutex::new(0), Condvar::new()),
        })
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn in_flight_dispatches(&self) -> usize {
        let (count, _) = &self.dispatch_sync;
        *count.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn wait_for_dispatches_to_finish(&self) {
        let (count, condvar) = &self.dispatch_sync;
        let mut count = count.lock().unwrap_or_else(|p| p.into_inner());
        while *count > 0 {
            count = condvar.wait(count).unwrap_or_else(|p| p.into_inner());
        }
    }

    fn lock(&self, out: *mut vst3::Steinberg::Vst::DataExchangeBlock) -> tresult {
        let Some(block_id) = self.available.pop() else {
            return kOutOfMemory;
        };
        let Some(block) = self.blocks.get(block_id as usize) else {
            return kInternalError;
        };
        if block
            .state
            .compare_exchange(
                BLOCK_AVAILABLE,
                BLOCK_LOCKED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return kInternalError;
        }
        // SAFETY: caller verified `out` is non-null and writable per the VST3 contract.
        unsafe {
            (*out).data = block.ptr.as_ptr().cast();
            (*out).size = self.block_size as u32;
            (*out).blockID = block_id;
        }
        kResultTrue
    }

    fn free(&self, block_id: u32, send: bool) -> tresult {
        let Some(block) = self.blocks.get(block_id as usize) else {
            return kInvalidArgument;
        };
        if block
            .state
            .compare_exchange(
                BLOCK_LOCKED,
                if send { BLOCK_PENDING } else { BLOCK_AVAILABLE },
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return kInvalidArgument;
        }
        let pushed = if send {
            self.pending.push(block_id)
        } else {
            self.available.push(block_id)
        };
        if pushed.is_err() {
            block.state.store(BLOCK_LOCKED, Ordering::Release);
            return kInternalError;
        }
        kResultTrue
    }

    fn recycle(&self, block_id: u32) {
        if let Some(block) = self.blocks.get(block_id as usize) {
            block.state.store(BLOCK_AVAILABLE, Ordering::Release);
            let _ = self.available.push(block_id);
        }
    }
}

/// RAII dispatch lease keeping `ExchangeQueue::dispatch_sync` accurate even on panic.
struct DispatchLease<'a> {
    queue: &'a ExchangeQueue,
    state: &'a DataExchangeState,
    background: bool,
}

impl<'a> DispatchLease<'a> {
    fn acquire(queue: &'a ExchangeQueue, state: &'a DataExchangeState, background: bool) -> Self {
        let (count, _) = &queue.dispatch_sync;
        let mut count = count.lock().unwrap_or_else(|p| p.into_inner());
        *count += 1;
        Self {
            queue,
            state,
            background,
        }
    }
}

impl Drop for DispatchLease<'_> {
    fn drop(&mut self) {
        let (count, condvar) = &self.queue.dispatch_sync;
        let mut count = count.lock().unwrap_or_else(|p| p.into_inner());
        *count = count.saturating_sub(1);
        if *count == 0 {
            condvar.notify_all();
        }
        drop(count);
        if self.background {
            let (sequence, wake) = &self.state.worker_progress;
            let mut sequence = sequence.lock().unwrap_or_else(|p| p.into_inner());
            *sequence = sequence.wrapping_add(1);
            wake.notify_all();
        }
    }
}

enum QueueSlot {
    Empty,
    /// Slot reserved while `IDataExchangeReceiver::queueOpened` runs outside `lifecycle`.
    Opening,
    Open(Arc<ExchangeQueue>),
}

#[derive(Default)]
struct SnapshotSink {
    blocks: VecDeque<OwnedDataExchangeBlock>,
    bytes: usize,
}

/// State shared by the host context, the audio callback, and one lazily-spawned background
/// dispatcher thread.
pub struct DataExchangeState {
    /// Realtime fast-path pointer table read by `lock_block` and `free_block` without locking.
    /// Every non-null entry points to an `Arc<ExchangeQueue>` currently held in `lifecycle`.
    queues: [AtomicPtr<ExchangeQueue>; MAX_QUEUES],
    generations: [AtomicU32; MAX_QUEUES],
    /// Guards queue table mutations (`open_queue`, `close_queue`, `shutdown`) and cloning
    /// `Arc<ExchangeQueue>` handles for dispatch. Never held across vendor callbacks.
    lifecycle: Mutex<[QueueSlot; MAX_QUEUES]>,
    receiver: Mutex<Option<ComPtr<IDataExchangeReceiver>>>,
    processor: AtomicPtr<IAudioProcessor>,
    active: AtomicBool,
    in_process: AtomicBool,
    /// Set by `free_block` when background blocks were queued during `process()` and flushed
    /// once in `leave_process()`, avoiding per-block `unpark()` syscalls inside the callback.
    background_wake_pending: AtomicBool,
    allocated_bytes: AtomicUsize,
    /// Cache-line padded away from audio-thread atomics (`in_process`, `background_wake_pending`)
    /// so foreground UI ticks do not cause false sharing on every audio block.
    _pad_ui: [u8; 64],
    foreground_cursor: AtomicUsize,
    snapshots: Mutex<SnapshotSink>,
    control_thread: ThreadId,
    self_weak: OnceLock<Weak<Self>>,
    worker_stop: AtomicBool,
    worker_thread: OnceLock<Thread>,
    worker_join: Mutex<Option<JoinHandle<()>>>,
    worker_progress: (Mutex<u64>, Condvar),
}

// SAFETY: All interior state is synchronized via atomics or mutexes; `IDataExchangeReceiver` and
// `IAudioProcessor` pointers are only dereferenced on the thread allowed by the VST3 contract.
unsafe impl Send for DataExchangeState {}
unsafe impl Sync for DataExchangeState {}

impl DataExchangeState {
    pub fn new() -> Arc<Self> {
        let state = Arc::new(Self {
            queues: std::array::from_fn(|_| AtomicPtr::new(ptr::null_mut())),
            generations: std::array::from_fn(|_| AtomicU32::new(0)),
            lifecycle: Mutex::new(std::array::from_fn(|_| QueueSlot::Empty)),
            receiver: Mutex::new(None),
            processor: AtomicPtr::new(ptr::null_mut()),
            active: AtomicBool::new(false),
            in_process: AtomicBool::new(false),
            background_wake_pending: AtomicBool::new(false),
            allocated_bytes: AtomicUsize::new(0),
            _pad_ui: [0; 64],
            foreground_cursor: AtomicUsize::new(0),
            snapshots: Mutex::new(SnapshotSink::default()),
            control_thread: thread::current().id(),
            self_weak: OnceLock::new(),
            worker_stop: AtomicBool::new(false),
            worker_thread: OnceLock::new(),
            worker_join: Mutex::new(None),
            worker_progress: (Mutex::new(0), Condvar::new()),
        });
        let _ = state.self_weak.set(Arc::downgrade(&state));
        state
    }

    /// Lazily spawn the background dispatcher thread when a queue actually requests background
    /// delivery, so host contexts that never open a background queue do not create idle OS threads.
    fn ensure_worker_started(&self) {
        if self.worker_thread.get().is_some() || self.worker_stop.load(Ordering::Acquire) {
            return;
        }
        let mut join_slot = self.worker_join.lock().unwrap_or_else(|p| p.into_inner());
        if join_slot.is_some() || self.worker_stop.load(Ordering::Acquire) {
            return;
        }
        let Some(weak) = self.self_weak.get().cloned() else {
            return;
        };
        match thread::Builder::new()
            .name("vst3-data-exchange".to_string())
            .spawn(move || loop {
                if weak
                    .upgrade()
                    .is_none_or(|state| state.worker_stop.load(Ordering::Acquire))
                {
                    break;
                }
                thread::park();
                let Some(state) = weak.upgrade() else {
                    break;
                };
                if state.worker_stop.load(Ordering::Acquire) {
                    break;
                }
                state.dispatch_background();
                let (sequence, wake) = &state.worker_progress;
                let mut sequence = sequence.lock().unwrap_or_else(|p| p.into_inner());
                *sequence = sequence.wrapping_add(1);
                wake.notify_all();
            }) {
            Ok(join) => {
                let _ = self.worker_thread.set(join.thread().clone());
                *join_slot = Some(join);
            }
            Err(err) => {
                log::error!("failed to spawn VST3 data-exchange dispatcher: {err}");
            }
        }
    }

    /// Stop and join the background dispatcher thread, if it was spawned. Idempotent.
    fn stop_worker(&self) {
        self.worker_stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker_thread.get() {
            worker.unpark();
        }
        let join = self
            .worker_join
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(join) = join {
            let _ = join.join();
        }
    }

    pub fn configure(
        &self,
        processor: *mut IAudioProcessor,
        receiver: Option<ComPtr<IDataExchangeReceiver>>,
    ) {
        self.processor.store(processor, Ordering::Release);
        *self.receiver.lock().unwrap_or_else(|p| p.into_inner()) = receiver;
    }

    pub fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::Release);
    }

    pub fn enter_process(&self) {
        self.in_process.store(true, Ordering::Release);
    }

    pub fn leave_process(&self) {
        self.in_process.store(false, Ordering::Release);
        if self.background_wake_pending.swap(false, Ordering::AcqRel) {
            if let Some(worker) = self.worker_thread.get() {
                worker.unpark();
            }
        }
    }

    fn queue(&self, id: u32) -> Option<&ExchangeQueue> {
        let slot = (id & ((1 << QUEUE_INDEX_BITS) - 1)) as usize;
        let ptr = self.queues.get(slot)?.load(Ordering::Acquire);
        // SAFETY: `lock_block`/`free_block` only call this while `active` is true, and
        // `close_queue` refuses to remove or drop any queue while `active` is true.
        let queue = unsafe { ptr.as_ref()? };
        (queue.id == id).then_some(queue)
    }

    fn reserve_bytes(&self, bytes: usize) -> bool {
        // compare_exchange_weak works on the Rust 1.85 MSRV; try_update does not.
        let mut current = self.allocated_bytes.load(Ordering::Acquire);
        loop {
            let Some(next) = current
                .checked_add(bytes)
                .filter(|next| *next <= MAX_TOTAL_QUEUE_BYTES)
            else {
                return false;
            };
            match self.allocated_bytes.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(observed) => current = observed,
            }
        }
    }

    fn clear_opening_slot(&self, slot: usize, reserved_bytes: usize) {
        let mut slots = self.lifecycle.lock().unwrap_or_else(|p| p.into_inner());
        if matches!(slots.get(slot), Some(QueueSlot::Opening)) {
            slots[slot] = QueueSlot::Empty;
        }
        drop(slots);
        self.allocated_bytes
            .fetch_sub(reserved_bytes, Ordering::AcqRel);
    }

    pub unsafe fn open_queue(
        &self,
        processor: *mut IAudioProcessor,
        block_size: u32,
        num_blocks: u32,
        alignment: u32,
        user_context_id: u32,
        out_id: *mut u32,
    ) -> tresult {
        if out_id.is_null() {
            return kInvalidArgument;
        }
        *out_id = InvalidDataExchangeQueueID;
        if thread::current().id() != self.control_thread
            || self.active.load(Ordering::Acquire)
            || self.worker_stop.load(Ordering::Acquire)
            || processor.is_null()
            || processor != self.processor.load(Ordering::Acquire)
        {
            return kInvalidArgument;
        }
        let (block_size, num_blocks) = (block_size as usize, num_blocks as usize);
        if block_size == 0
            || block_size > MAX_BLOCK_SIZE
            || num_blocks == 0
            || num_blocks > MAX_BLOCKS_PER_QUEUE
        {
            return kInvalidArgument;
        }
        let alignment = if alignment == 0 {
            std::mem::align_of::<u128>()
        } else {
            alignment as usize
        };
        if !alignment.is_power_of_two() {
            return kInvalidArgument;
        }
        let Some(total_bytes) = block_size.checked_mul(num_blocks) else {
            return kInvalidArgument;
        };
        if !self.reserve_bytes(total_bytes) {
            return kOutOfMemory;
        }

        let (slot, id) = {
            let mut slots = self.lifecycle.lock().unwrap_or_else(|p| p.into_inner());
            let Some(slot) = slots.iter().position(|s| matches!(s, QueueSlot::Empty)) else {
                drop(slots);
                self.allocated_bytes
                    .fetch_sub(total_bytes, Ordering::AcqRel);
                return kOutOfMemory;
            };
            slots[slot] = QueueSlot::Opening;
            let generation = self.generations[slot]
                .fetch_add(1, Ordering::AcqRel)
                .wrapping_add(1)
                & ((1 << (31 - QUEUE_INDEX_BITS)) - 1);
            let id = (generation << QUEUE_INDEX_BITS) | slot as u32;
            (slot, id)
        };

        let receiver = self
            .receiver
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let Some(receiver) = receiver else {
            self.clear_opening_slot(slot, total_bytes);
            return kNoInterface;
        };
        let Some(mut queue) = ExchangeQueue::new(
            id,
            user_context_id,
            block_size,
            num_blocks,
            alignment,
            false,
        ) else {
            self.clear_opening_slot(slot, total_bytes);
            return kOutOfMemory;
        };

        // Call `queueOpened` outside the lifecycle lock so a reentrant plugin cannot deadlock.
        let mut background = 0;
        receiver.queueOpened(user_context_id, block_size as u32, &mut background);
        queue.background = background != 0;
        if queue.background {
            self.ensure_worker_started();
        }

        let queue = Arc::new(queue);
        let raw_ptr = Arc::as_ptr(&queue) as *mut ExchangeQueue;
        {
            let mut slots = self.lifecycle.lock().unwrap_or_else(|p| p.into_inner());
            self.queues[slot].store(raw_ptr, Ordering::Release);
            slots[slot] = QueueSlot::Open(queue);
        }
        *out_id = id;
        kResultTrue
    }

    pub unsafe fn close_queue(&self, id: u32) -> tresult {
        if thread::current().id() != self.control_thread || self.active.load(Ordering::Acquire) {
            return kInvalidArgument;
        }
        let slot = (id & ((1 << QUEUE_INDEX_BITS) - 1)) as usize;
        if slot >= MAX_QUEUES {
            return kInvalidArgument;
        }

        // Inspect whether this is a background queue first so we can let the background worker
        // finish draining pending blocks on the background thread before removing the slot.
        let bg_queue = {
            let slots = self.lifecycle.lock().unwrap_or_else(|p| p.into_inner());
            match &slots[slot] {
                QueueSlot::Open(queue) if queue.id == id && queue.background => {
                    Some(Arc::clone(queue))
                }
                QueueSlot::Open(queue) if queue.id == id => None,
                _ => return kInvalidArgument,
            }
        };

        if let Some(bg_queue) = bg_queue {
            self.drain_background_queue_on_worker(&bg_queue);
        }

        let (queue, reentrant) = {
            let mut slots = self.lifecycle.lock().unwrap_or_else(|p| p.into_inner());
            let matches_id = matches!(&slots[slot], QueueSlot::Open(q) if q.id == id);
            if !matches_id {
                return kInvalidArgument;
            }
            let QueueSlot::Open(queue) = std::mem::replace(&mut slots[slot], QueueSlot::Empty)
            else {
                return kInvalidArgument;
            };
            self.queues[slot].store(ptr::null_mut(), Ordering::Release);
            let reentrant = !queue.background && queue.in_flight_dispatches() > 0;
            if reentrant || queue.background {
                queue.closed.store(true, Ordering::Release);
            }
            (queue, reentrant)
        };

        if queue.background {
            // Wait for any in-flight background callback on this queue to return before invoking
            // `queueClosed` on the control thread.
            queue.wait_for_dispatches_to_finish();
        } else if !reentrant {
            // Non-reentrant foreground close: deliver any remaining pending blocks before closing.
            self.dispatch_queue_blocks(&queue, false, usize::MAX, false);
            queue.closed.store(true, Ordering::Release);
        }

        if let Some(receiver) = self
            .receiver
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            receiver.queueClosed(queue.user_context_id);
        }
        self.allocated_bytes
            .fetch_sub(queue.total_bytes, Ordering::AcqRel);
        drop(queue);
        kResultTrue
    }

    pub unsafe fn lock_block(
        &self,
        id: u32,
        out: *mut vst3::Steinberg::Vst::DataExchangeBlock,
    ) -> tresult {
        if out.is_null() {
            return kInvalidArgument;
        }
        (*out).data = ptr::null_mut();
        (*out).size = 0;
        (*out).blockID = InvalidDataExchangeBlockID;
        if !self.active.load(Ordering::Acquire) || !self.in_process.load(Ordering::Acquire) {
            return kInvalidArgument;
        }
        self.queue(id)
            .map_or(kInvalidArgument, |queue| queue.lock(out))
    }

    pub fn free_block(&self, id: u32, block_id: u32, send: bool) -> tresult {
        if !self.active.load(Ordering::Acquire) || !self.in_process.load(Ordering::Acquire) {
            return kInvalidArgument;
        }
        let Some(queue) = self.queue(id) else {
            return kInvalidArgument;
        };
        let result = queue.free(block_id, send);
        if result == kResultTrue && send && queue.background {
            // Coalesce wakeups: if `leave_process()` will run at the end of the block, defer
            // `unpark()` there so multiple background sends per callback issue at most one wakeup.
            self.background_wake_pending.store(true, Ordering::Release);
            if !self.in_process.load(Ordering::Acquire)
                && self.background_wake_pending.swap(false, Ordering::AcqRel)
            {
                if let Some(worker) = self.worker_thread.get() {
                    worker.unpark();
                }
            }
        }
        result
    }

    /// Snapshot the currently open queues matching `background` into a stack buffer while briefly
    /// holding `lifecycle`, then release `lifecycle` before any vendor callback runs.
    fn snapshot_queues(
        &self,
        background: bool,
    ) -> ([Option<Arc<ExchangeQueue>>; MAX_QUEUES], usize) {
        let mut out: [Option<Arc<ExchangeQueue>>; MAX_QUEUES] = std::array::from_fn(|_| None);
        let mut count = 0;
        let slots = self.lifecycle.lock().unwrap_or_else(|p| p.into_inner());
        for slot in slots.iter() {
            if let QueueSlot::Open(queue) = slot {
                if queue.background == background && !queue.is_closed() {
                    out[count] = Some(Arc::clone(queue));
                    count += 1;
                }
            }
        }
        (out, count)
    }

    /// Deliver up to `max_blocks` pending blocks from `queue` without holding `self.lifecycle`.
    fn dispatch_queue_blocks(
        &self,
        queue: &ExchangeQueue,
        on_background_thread: bool,
        max_blocks: usize,
        capture_snapshots: bool,
    ) -> usize {
        if max_blocks == 0 || queue.is_closed() {
            return 0;
        }
        let _lease = DispatchLease::acquire(queue, self, on_background_thread);
        let receiver = self
            .receiver
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let mut delivered = 0;
        while delivered < max_blocks {
            if queue.is_closed() {
                break;
            }
            let Some(block_id) = queue.pending.pop() else {
                break;
            };
            let Some(block) = queue.blocks.get(block_id as usize) else {
                continue;
            };
            if capture_snapshots {
                // SAFETY: `block.ptr` is valid and immutable while `BLOCK_PENDING`.
                let bytes =
                    unsafe { std::slice::from_raw_parts(block.ptr.as_ptr(), queue.block_size) };
                self.push_snapshot(OwnedDataExchangeBlock {
                    queue_id: queue.id,
                    user_context_id: queue.user_context_id,
                    block_id,
                    data: bytes.to_vec(),
                });
            }
            if let Some(ref receiver) = receiver {
                let mut raw = vst3::Steinberg::Vst::DataExchangeBlock {
                    data: block.ptr.as_ptr().cast(),
                    size: queue.block_size as u32,
                    blockID: block_id,
                };
                // SAFETY: `queue` is kept alive by the caller's `Arc` for the entire callback,
                // so `raw.data` stays valid even if the callback reentrantly closes the queue.
                unsafe {
                    receiver.onDataExchangeBlocksReceived(
                        queue.user_context_id,
                        1,
                        &mut raw,
                        u8::from(on_background_thread),
                    );
                }
            }
            queue.recycle(block_id);
            delivered += 1;
        }
        delivered
    }

    fn push_snapshot(&self, block: OwnedDataExchangeBlock) {
        let mut sink = self.snapshots.lock().unwrap_or_else(|p| p.into_inner());
        while sink.blocks.len() >= MAX_SNAPSHOT_BLOCKS
            || sink
                .bytes
                .checked_add(block.data.len())
                .is_none_or(|bytes| bytes > MAX_SNAPSHOT_BYTES)
        {
            let Some(oldest) = sink.blocks.pop_front() else {
                return;
            };
            sink.bytes = sink.bytes.saturating_sub(oldest.data.len());
        }
        sink.bytes += block.data.len();
        sink.blocks.push_back(block);
    }

    fn dispatch_background(&self) {
        let (queues, count) = self.snapshot_queues(true);
        for queue in queues.into_iter().take(count).flatten() {
            // Background delivery retains bounded diagnostic snapshots so
            // `Plugin::take_data_exchange_blocks` continues to observe background queues too.
            self.dispatch_queue_blocks(&queue, true, usize::MAX, true);
        }
    }

    /// Pump foreground queues on the control thread with a bounded per-tick budget and without
    /// capturing diagnostic copies.
    ///
    /// Returns the number of blocks delivered to the plugin's `IDataExchangeReceiver`. Does
    /// nothing off the control thread.
    pub fn service_foreground(&self) -> usize {
        self.service_foreground_bounded(MAX_FOREGROUND_BLOCKS_PER_TICK)
    }

    /// Bounded foreground delivery used by [`Self::service_foreground`] and tests.
    ///
    /// Delivers round-robin across open foreground queues starting from a rotating cursor so no
    /// single noisy queue can starve siblings within the `max_blocks` budget.
    pub(crate) fn service_foreground_bounded(&self, max_blocks: usize) -> usize {
        if max_blocks == 0 || thread::current().id() != self.control_thread {
            return 0;
        }
        let (queues, count) = self.snapshot_queues(false);
        if count == 0 {
            return 0;
        }
        let start = self.foreground_cursor.fetch_add(1, Ordering::Relaxed) % count;
        let mut delivered = 0;
        while delivered < max_blocks {
            let mut progress = false;
            for offset in 0..count {
                if delivered >= max_blocks {
                    break;
                }
                let idx = (start + offset) % count;
                let Some(ref queue) = queues[idx] else {
                    continue;
                };
                let sent = self.dispatch_queue_blocks(queue, false, 1, false);
                if sent > 0 {
                    delivered += sent;
                    progress = true;
                }
            }
            if !progress {
                break;
            }
        }
        delivered
    }

    fn dispatch_foreground_all(&self, capture_snapshots: bool) {
        if thread::current().id() != self.control_thread {
            return;
        }
        let (queues, count) = self.snapshot_queues(false);
        for queue in queues.into_iter().take(count).flatten() {
            self.dispatch_queue_blocks(&queue, false, usize::MAX, capture_snapshots);
        }
    }

    fn has_background_work(&self) -> bool {
        let slots = self.lifecycle.lock().unwrap_or_else(|p| p.into_inner());
        slots.iter().any(|slot| match slot {
            QueueSlot::Open(queue) => {
                queue.background && (!queue.pending.is_empty() || queue.in_flight_dispatches() > 0)
            }
            QueueSlot::Empty | QueueSlot::Opening => false,
        })
    }

    fn drain_background_queue_on_worker(&self, queue: &ExchangeQueue) {
        while (!queue.pending.is_empty() || queue.in_flight_dispatches() > 0)
            && !self.worker_stop.load(Ordering::Acquire)
        {
            let Some(worker) = self.worker_thread.get() else {
                break;
            };
            let (sequence, wake) = &self.worker_progress;
            let sequence = sequence.lock().unwrap_or_else(|p| p.into_inner());
            worker.unpark();
            let _ = wake
                .wait_timeout(sequence, std::time::Duration::from_millis(10))
                .unwrap_or_else(|p| p.into_inner());
        }
    }

    /// Deliver all pending blocks before deactivation, as required by the VST3 contract.
    pub fn flush(&self) {
        self.dispatch_foreground_all(false);
        while self.has_background_work() && !self.worker_stop.load(Ordering::Acquire) {
            let Some(worker) = self.worker_thread.get() else {
                break;
            };
            let (sequence, wake) = &self.worker_progress;
            let sequence = sequence.lock().unwrap_or_else(|p| p.into_inner());
            worker.unpark();
            let _ = wake
                .wait_timeout(sequence, std::time::Duration::from_millis(10))
                .unwrap_or_else(|p| p.into_inner());
        }
    }

    /// Diagnostic drain: dispatches pending foreground blocks while capturing owned copies and
    /// drains the bounded snapshot sink.
    pub fn take_blocks(&self) -> Vec<OwnedDataExchangeBlock> {
        self.dispatch_foreground_all(true);
        let mut sink = self.snapshots.lock().unwrap_or_else(|p| p.into_inner());
        sink.bytes = 0;
        sink.blocks.drain(..).collect()
    }

    /// Flush pending blocks, join the background dispatcher thread, close every open queue, and
    /// drop the plugin-side references, undoing [`Self::configure`].
    ///
    /// Joining the worker thread and releasing the receiver here is what makes teardown sound:
    /// `HostApplication` is intentionally dropped *after* the plugin module (see `PluginImpl`'s
    /// `_host_app` field). Leaving either the worker thread running or the receiver COM reference
    /// alive would outlive `ModuleExit` / module unload and risk executing or releasing through an
    /// unmapped plugin vtable.
    pub fn shutdown(&self) {
        self.flush();
        self.stop_worker();
        self.active.store(false, Ordering::Release);

        let remaining: Vec<Arc<ExchangeQueue>> = {
            let mut slots = self.lifecycle.lock().unwrap_or_else(|p| p.into_inner());
            let mut out = Vec::new();
            for (slot_idx, slot) in slots.iter_mut().enumerate() {
                if let QueueSlot::Open(queue) = std::mem::replace(slot, QueueSlot::Empty) {
                    queue.closed.store(true, Ordering::Release);
                    self.queues[slot_idx].store(ptr::null_mut(), Ordering::Release);
                    out.push(queue);
                }
            }
            out
        };

        let receiver = self
            .receiver
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        for queue in remaining {
            if let Some(ref receiver) = receiver {
                // SAFETY: `lifecycle` is not held and the worker thread has already joined.
                unsafe {
                    receiver.queueClosed(queue.user_context_id);
                }
            }
            self.allocated_bytes
                .fetch_sub(queue.total_bytes, Ordering::AcqRel);
            drop(queue);
        }

        self.processor.store(ptr::null_mut(), Ordering::Release);
        // Taken out of the mutex first: `release` runs plugin code, which is free to re-enter
        // the host, and must not do so while this lock is held.
        let receiver = self
            .receiver
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        drop(receiver);
    }
}

impl Drop for DataExchangeState {
    fn drop(&mut self) {
        self.stop_worker();
        let mut slots = self.lifecycle.lock().unwrap_or_else(|p| p.into_inner());
        for (slot_idx, slot) in slots.iter_mut().enumerate() {
            *slot = QueueSlot::Empty;
            self.queues[slot_idx].store(ptr::null_mut(), Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    use vst3::{Class, ComWrapper};

    /// Dummy non-null processor pointer used only for pointer identity checks in unit tests.
    fn fake_processor() -> *mut IAudioProcessor {
        std::ptr::NonNull::<IAudioProcessor>::dangling().as_ptr()
    }

    type OnBlocksHook = Box<dyn Fn(u32, u32, &[u8], bool) + Send + Sync>;
    type ReceivedBlock = (u32, Vec<u8>, bool, ThreadId);

    struct MockReceiver {
        request_background: Box<dyn Fn(u32) -> bool + Send + Sync>,
        opened: Mutex<Vec<(u32, u32)>>,
        closed: Mutex<Vec<u32>>,
        received: Mutex<Vec<ReceivedBlock>>,
        on_blocks: Option<OnBlocksHook>,
    }

    impl MockReceiver {
        fn new(background: bool) -> ComWrapper<Self> {
            Self::with_hooks(move |_| background, None)
        }

        fn with_hooks(
            request_background: impl Fn(u32) -> bool + Send + Sync + 'static,
            on_blocks: Option<OnBlocksHook>,
        ) -> ComWrapper<Self> {
            ComWrapper::new(Self {
                request_background: Box::new(request_background),
                opened: Mutex::new(Vec::new()),
                closed: Mutex::new(Vec::new()),
                received: Mutex::new(Vec::new()),
                on_blocks,
            })
        }

        fn received_blocks(&self) -> Vec<ReceivedBlock> {
            self.received.lock().unwrap().clone()
        }

        fn closed_queues(&self) -> Vec<u32> {
            self.closed.lock().unwrap().clone()
        }
    }

    impl Class for MockReceiver {
        type Interfaces = (IDataExchangeReceiver,);
    }

    impl IDataExchangeReceiverTrait for MockReceiver {
        unsafe fn queueOpened(
            &self,
            user_context_id: DataExchangeUserContextID,
            block_size: uint32,
            dispatch_on_background_thread: *mut TBool,
        ) {
            self.opened
                .lock()
                .unwrap()
                .push((user_context_id, block_size));
            if !dispatch_on_background_thread.is_null() {
                *dispatch_on_background_thread =
                    u8::from((self.request_background)(user_context_id));
            }
        }

        unsafe fn queueClosed(&self, user_context_id: DataExchangeUserContextID) {
            self.closed.lock().unwrap().push(user_context_id);
        }

        unsafe fn onDataExchangeBlocksReceived(
            &self,
            user_context_id: DataExchangeUserContextID,
            num_blocks: uint32,
            blocks: *mut vst3::Steinberg::Vst::DataExchangeBlock,
            on_background_thread: TBool,
        ) {
            let slice = std::slice::from_raw_parts(blocks, num_blocks as usize);
            for block in slice {
                let data = std::slice::from_raw_parts(block.data.cast::<u8>(), block.size as usize)
                    .to_vec();
                self.received.lock().unwrap().push((
                    user_context_id,
                    data.clone(),
                    on_background_thread != 0,
                    thread::current().id(),
                ));
                if let Some(ref hook) = self.on_blocks {
                    hook(
                        user_context_id,
                        block.blockID,
                        &data,
                        on_background_thread != 0,
                    );
                }
            }
        }
    }

    fn enqueue_block(state: &DataExchangeState, queue_id: u32, payload: &[u8]) {
        state.set_active(true);
        state.enter_process();
        let mut raw = vst3::Steinberg::Vst::DataExchangeBlock {
            data: ptr::null_mut(),
            size: 0,
            blockID: InvalidDataExchangeBlockID,
        };
        assert_eq!(unsafe { state.lock_block(queue_id, &mut raw) }, kResultTrue);
        assert!(payload.len() <= raw.size as usize);
        unsafe {
            ptr::copy_nonoverlapping(payload.as_ptr(), raw.data.cast::<u8>(), payload.len());
        }
        assert_eq!(state.free_block(queue_id, raw.blockID, true), kResultTrue);
        state.leave_process();
    }

    #[test]
    fn concurrent_reservations_respect_the_total_budget_and_reject_overflow() {
        let state = DataExchangeState::new();
        let barrier = std::sync::Barrier::new(16);
        let successes = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..16)
                .map(|_| {
                    let state = &state;
                    let barrier = &barrier;
                    scope.spawn(move || {
                        barrier.wait();
                        state.reserve_bytes(MAX_TOTAL_QUEUE_BYTES / 8)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| usize::from(h.join().unwrap()))
                .sum::<usize>()
        });
        assert_eq!(successes, 8);
        assert_eq!(
            state.allocated_bytes.load(Ordering::Acquire),
            MAX_TOTAL_QUEUE_BYTES
        );
        assert!(!state.reserve_bytes(1));
        assert!(!state.reserve_bytes(usize::MAX));
    }

    #[test]
    fn exchange_queue_exhausts_and_recycles_without_allocating() {
        let queue = ExchangeQueue::new(32, 7, 64, 2, 32, false).unwrap();
        let mut first = vst3::Steinberg::Vst::DataExchangeBlock {
            data: ptr::null_mut(),
            size: 0,
            blockID: InvalidDataExchangeBlockID,
        };
        let mut second = first;
        let mut exhausted = first;
        assert_eq!(queue.lock(&mut first), kResultTrue);
        assert_eq!(queue.lock(&mut second), kResultTrue);
        assert_eq!(queue.lock(&mut exhausted), kOutOfMemory);
        assert_eq!((first.data as usize) % 32, 0);
        assert_eq!(first.size, 64);

        assert_eq!(queue.free(first.blockID, true), kResultTrue);
        assert_eq!(queue.free(first.blockID, true), kInvalidArgument);
        let pending = queue.pending.pop().unwrap();
        assert_eq!(pending, first.blockID);
        queue.recycle(pending);

        let mut recycled = exhausted;
        assert_eq!(queue.lock(&mut recycled), kResultTrue);
        assert_eq!(recycled.blockID, first.blockID);
        assert_eq!(queue.free(recycled.blockID, false), kResultTrue);
        assert_eq!(queue.free(second.blockID, false), kResultTrue);
    }

    #[test]
    fn exchange_queue_rejects_invalid_layouts() {
        assert!(ExchangeQueue::new(1, 0, 0, 1, 8, false).is_none());
        assert!(ExchangeQueue::new(1, 0, 8, 1, 3, false).is_none());
    }

    #[test]
    fn foreground_service_is_bounded_recycles_blocks_and_skips_diagnostic_copies() {
        let state = DataExchangeState::new();
        let receiver = MockReceiver::new(false);
        let proc_ptr = fake_processor();
        state.configure(proc_ptr, receiver.to_com_ptr::<IDataExchangeReceiver>());

        let mut q1 = InvalidDataExchangeQueueID;
        let mut q2 = InvalidDataExchangeQueueID;
        assert_eq!(
            unsafe { state.open_queue(proc_ptr, 16, 8, 16, 101, &mut q1) },
            kResultTrue
        );
        assert_eq!(
            unsafe { state.open_queue(proc_ptr, 16, 8, 16, 202, &mut q2) },
            kResultTrue
        );

        for i in 0..5u8 {
            enqueue_block(&state, q1, &[1, i]);
            enqueue_block(&state, q2, &[2, i]);
        }

        // Off-thread service must not invoke foreground receiver callbacks.
        let off_thread = thread::scope(|s| s.spawn(|| state.service_foreground()).join().unwrap());
        assert_eq!(off_thread, 0);
        assert!(receiver.received_blocks().is_empty());

        // Bounded tick delivers only 4 blocks total (2 from each queue via round-robin)
        // and must NOT copy into the diagnostic snapshot sink.
        let delivered = state.service_foreground_bounded(4);
        assert_eq!(delivered, 4);
        assert!(state.snapshots.lock().unwrap().blocks.is_empty());
        let batch1 = receiver.received_blocks();
        assert_eq!(batch1.len(), 4);
        assert_eq!(batch1.iter().filter(|(ctx, ..)| *ctx == 101).count(), 2);
        assert_eq!(batch1.iter().filter(|(ctx, ..)| *ctx == 202).count(), 2);
        assert!(batch1
            .iter()
            .all(|(_, _, bg, tid)| !bg && *tid == thread::current().id()));

        // Remaining 6 blocks arrive on the next tick, and blocks are recycled so new locks succeed.
        assert_eq!(state.service_foreground_bounded(10), 6);
        assert_eq!(receiver.received_blocks().len(), 10);
        assert!(state.snapshots.lock().unwrap().blocks.is_empty());

        enqueue_block(&state, q1, &[9, 9]);
        // Explicit diagnostic drain captures the block copy.
        let snapshots = state.take_blocks();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].user_context_id, 101);
        assert_eq!(&snapshots[0].data[..2], &[9, 9]);

        state.shutdown();
    }

    #[test]
    fn callback_triggered_reentrant_queue_close_does_not_deadlock_or_deliver_after_close() {
        let state = DataExchangeState::new();
        let queue_id_cell = Arc::new(AtomicU32::new(InvalidDataExchangeQueueID));
        let close_result = Arc::new(AtomicU32::new(u32::MAX));

        let hook_state = Arc::clone(&state);
        let hook_qid = Arc::clone(&queue_id_cell);
        let hook_res = Arc::clone(&close_result);
        let receiver = MockReceiver::with_hooks(
            |_| false,
            Some(Box::new(move |_ctx, _block_id, _data, _bg| {
                let qid = hook_qid.load(Ordering::Acquire);
                let res = unsafe { hook_state.close_queue(qid) };
                hook_res.store(res as u32, Ordering::Release);
            })),
        );
        let proc_ptr = fake_processor();
        state.configure(proc_ptr, receiver.to_com_ptr::<IDataExchangeReceiver>());

        let mut qid = InvalidDataExchangeQueueID;
        assert_eq!(
            unsafe { state.open_queue(proc_ptr, 16, 4, 16, 77, &mut qid) },
            kResultTrue
        );
        queue_id_cell.store(qid, Ordering::Release);

        enqueue_block(&state, qid, &[0xAA, 1]);
        enqueue_block(&state, qid, &[0xAA, 2]);
        // Transition to inactive so VST3 allows `closeQueue` inside the callback.
        state.set_active(false);

        let delivered = state.service_foreground();
        assert_eq!(
            delivered, 1,
            "reentrant close must stop delivering subsequent pending blocks"
        );
        assert_eq!(close_result.load(Ordering::Acquire) as tresult, kResultTrue);
        assert_eq!(receiver.closed_queues(), vec![77]);
        assert_eq!(receiver.received_blocks().len(), 1);
        assert_eq!(state.allocated_bytes.load(Ordering::Acquire), 0);

        // Closing again after reentrant close returns kInvalidArgument (not double-closed).
        assert_eq!(unsafe { state.close_queue(qid) }, kInvalidArgument);
        assert_eq!(receiver.closed_queues(), vec![77]);

        state.shutdown();
    }

    #[test]
    fn background_and_foreground_queues_dispatch_independently() {
        let state = DataExchangeState::new();
        let bg_entered = Arc::new(Barrier::new(2));
        let bg_release = Arc::new(Barrier::new(2));

        let entered_clone = Arc::clone(&bg_entered);
        let release_clone = Arc::clone(&bg_release);
        let receiver = MockReceiver::with_hooks(
            |ctx| ctx == 2,
            Some(Box::new(move |ctx, _block_id, _data, bg| {
                if ctx == 2 {
                    assert!(bg, "queue 2 must dispatch on background thread");
                    entered_clone.wait();
                    release_clone.wait();
                }
            })),
        );
        let proc_ptr = fake_processor();
        state.configure(proc_ptr, receiver.to_com_ptr::<IDataExchangeReceiver>());

        let mut fg_id = InvalidDataExchangeQueueID;
        let mut bg_id = InvalidDataExchangeQueueID;
        assert_eq!(
            unsafe { state.open_queue(proc_ptr, 16, 4, 16, 1, &mut fg_id) },
            kResultTrue
        );
        assert_eq!(
            unsafe { state.open_queue(proc_ptr, 16, 4, 16, 2, &mut bg_id) },
            kResultTrue
        );

        // Trigger the background callback and wait until the worker is actively inside it.
        enqueue_block(&state, bg_id, &[0xBB]);
        bg_entered.wait();

        // While the background callback is blocked, foreground servicing MUST proceed immediately
        // without blocking on the background queue or lifecycle lock.
        enqueue_block(&state, fg_id, &[0xFF]);
        assert_eq!(state.service_foreground(), 1);
        assert!(receiver
            .received_blocks()
            .iter()
            .any(|(ctx, data, bg, _)| *ctx == 1 && data[0] == 0xFF && !bg));

        // Let the background callback finish and verify it ran on a separate thread.
        bg_release.wait();
        state.flush();

        let blocks = receiver.received_blocks();
        let bg_block = blocks
            .iter()
            .find(|(ctx, ..)| *ctx == 2)
            .expect("background block delivered");
        assert!(bg_block.2);
        assert_ne!(bg_block.3, thread::current().id());

        state.shutdown();
    }

    #[test]
    fn shutdown_flushes_pending_blocks_joins_worker_before_drop_and_closes_queues() {
        let state = DataExchangeState::new();
        let receiver = MockReceiver::with_hooks(|ctx| ctx == 20, None);
        let proc_ptr = fake_processor();
        state.configure(proc_ptr, receiver.to_com_ptr::<IDataExchangeReceiver>());

        let mut fg_id = InvalidDataExchangeQueueID;
        let mut bg_id = InvalidDataExchangeQueueID;
        assert_eq!(
            unsafe { state.open_queue(proc_ptr, 32, 4, 16, 10, &mut fg_id) },
            kResultTrue
        );
        assert_eq!(
            unsafe { state.open_queue(proc_ptr, 32, 4, 16, 20, &mut bg_id) },
            kResultTrue
        );

        // Background worker must have been spawned lazily for queue 20.
        assert!(state.worker_join.lock().unwrap().is_some());

        // Enqueue pending blocks on BOTH foreground and background queues, leave `active == true`,
        // and call `shutdown()` directly (simulating plugin drop with pending work).
        enqueue_block(&state, fg_id, b"fg-last");
        enqueue_block(&state, bg_id, b"bg-last");

        state.shutdown();

        // Worker thread MUST already be joined inside `shutdown()`, BEFORE `DataExchangeState`
        // (and any plugin module) is dropped.
        assert!(
            state.worker_join.lock().unwrap().is_none(),
            "worker thread must be joined in shutdown() before drop"
        );
        assert!(state.worker_stop.load(Ordering::Acquire));
        assert!(state.receiver.lock().unwrap().is_none());
        assert_eq!(state.allocated_bytes.load(Ordering::Acquire), 0);

        let received = receiver.received_blocks();
        assert!(
            received
                .iter()
                .any(|(ctx, data, bg, _)| *ctx == 10 && &data[..7] == b"fg-last" && !bg),
            "pending foreground block must be delivered before shutdown closes queues"
        );
        assert!(
            received
                .iter()
                .any(|(ctx, data, bg, _)| *ctx == 20 && &data[..7] == b"bg-last" && *bg),
            "pending background block must be delivered before worker joins"
        );

        let mut closed = receiver.closed_queues();
        closed.sort_unstable();
        assert_eq!(closed, vec![10, 20]);

        // Shutdown is idempotent.
        state.shutdown();
    }
}
