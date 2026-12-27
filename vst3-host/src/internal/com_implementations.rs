//! Internal COM interface implementations for VST3

use crate::host::ConnectionPolicy;
use crate::midi::{PluginEvent, PluginEventData, MAX_EVENT_PAYLOAD_BYTES, MAX_EVENT_TEXT_UNITS};
use crate::plugin::StateContext;
use crossbeam_queue::ArrayQueue;
use std::collections::{HashMap, HashSet};
use std::ffi::CStr;
use std::os::raw::c_char;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::thread::{self, ThreadId};
use vst3::{Class, ComPtr, ComRef, ComWrapper, Interface, Steinberg::Vst::*, Steinberg::*};

// Host Application implementation.
//
// Many plugins (u-he, Waves, ...) query the context passed to `IComponent::initialize`
// for `IHostApplication` and dereference it. Passing a null context makes them crash.
// Providing a real host-application object that at least answers `getName` lets them
// initialize. `createInstance` below also vends the host-created objects they ask for
// (IMessage/IAttributeList), used to pass data between a plugin's component and controller.
struct ProgressState {
    active: HashSet<u64>,
    next_id: u64,
}

impl Default for ProgressState {
    fn default() -> Self {
        Self {
            active: HashSet::with_capacity(MAX_HOST_NOTIFICATIONS),
            next_id: 1,
        }
    }
}

pub struct HostApplication {
    data_exchange: Arc<super::data_exchange::DataExchangeState>,
    #[cfg(target_os = "linux")]
    run_loop: Arc<Mutex<RunLoopRegistry>>,
}

impl Default for HostApplication {
    fn default() -> Self {
        Self {
            data_exchange: super::data_exchange::DataExchangeState::new(),
            #[cfg(target_os = "linux")]
            run_loop: Arc::new(Mutex::new(RunLoopRegistry::new())),
        }
    }
}

impl HostApplication {
    pub fn configure_data_exchange(
        &self,
        processor: *mut IAudioProcessor,
        receiver: Option<ComPtr<IDataExchangeReceiver>>,
    ) {
        self.data_exchange.configure(processor, receiver);
    }

    pub fn set_data_exchange_active(&self, active: bool) {
        self.data_exchange.set_active(active);
    }

    pub fn enter_data_exchange_process(&self) {
        self.data_exchange.enter_process();
    }

    pub fn leave_data_exchange_process(&self) {
        self.data_exchange.leave_process();
    }

    pub fn flush_data_exchange(&self) {
        self.data_exchange.flush();
    }

    pub fn take_data_exchange_blocks(&self) -> Vec<crate::plugin::DataExchangeBlock> {
        self.data_exchange.take_blocks()
    }

    pub fn service_data_exchange(&self) -> usize {
        self.data_exchange.service_foreground()
    }

    pub fn data_exchange(&self) -> Arc<super::data_exchange::DataExchangeState> {
        Arc::clone(&self.data_exchange)
    }

    pub fn shutdown_data_exchange(&self) {
        self.data_exchange.shutdown();
    }

    /// Share this host context's Linux `IRunLoop` registry with the plugin's
    /// `HostPlugFrame` and `ControlShared` so both host-context and editor
    /// registrations are serviced together via `service_run_loop`.
    #[cfg(target_os = "linux")]
    pub fn run_loop(&self) -> Arc<Mutex<RunLoopRegistry>> {
        Arc::clone(&self.run_loop)
    }

    /// Close the Linux `IRunLoop` registry and release all retained plugin
    /// event/timer handler COM pointers before the plugin module unloads.
    #[cfg(target_os = "linux")]
    pub fn shutdown_run_loop(&self) {
        shutdown_run_loop(&self.run_loop);
    }
}

#[cfg(target_os = "linux")]
impl Class for HostApplication {
    // The standard SDK host context implements IHostApplication, IPlugInterfaceSupport,
    // IDataExchangeHandler, and (on Linux) Steinberg::Linux::IRunLoop so plugins can
    // register background timers and file descriptors via the host context as well as
    // through IPlugFrame.
    type Interfaces = (
        IHostApplication,
        IPlugInterfaceSupport,
        IDataExchangeHandler,
        vst3::Steinberg::Linux::IRunLoop,
    );
}

#[cfg(not(target_os = "linux"))]
impl Class for HostApplication {
    // The standard SDK host context implements both IHostApplication and
    // IPlugInterfaceSupport; plugins query the context for either.
    type Interfaces = (
        IHostApplication,
        IPlugInterfaceSupport,
        IDataExchangeHandler,
    );
}

#[cfg(target_os = "linux")]
impl vst3::Steinberg::Linux::IRunLoopTrait for HostApplication {
    unsafe fn registerEventHandler(
        &self,
        handler: *mut vst3::Steinberg::Linux::IEventHandler,
        fd: vst3::Steinberg::Linux::FileDescriptor,
    ) -> tresult {
        register_run_loop_event_handler(&self.run_loop, handler, fd, RunLoopOwner::HostContext)
    }

    unsafe fn unregisterEventHandler(
        &self,
        handler: *mut vst3::Steinberg::Linux::IEventHandler,
    ) -> tresult {
        unregister_run_loop_event_handler(&self.run_loop, handler)
    }

    unsafe fn registerTimer(
        &self,
        handler: *mut vst3::Steinberg::Linux::ITimerHandler,
        milliseconds: vst3::Steinberg::Linux::TimerInterval,
    ) -> tresult {
        register_run_loop_timer(
            &self.run_loop,
            handler,
            milliseconds,
            RunLoopOwner::HostContext,
        )
    }

    unsafe fn unregisterTimer(
        &self,
        handler: *mut vst3::Steinberg::Linux::ITimerHandler,
    ) -> tresult {
        unregister_run_loop_timer(&self.run_loop, handler)
    }
}

impl IPlugInterfaceSupportTrait for HostApplication {
    unsafe fn isPlugInterfaceSupported(&self, iid: *const TUID) -> tresult {
        if iid.is_null() {
            return kInvalidArgument;
        }
        // This interface describes plug-in-side interfaces the host knows how to consume.
        // Host callbacks such as IComponentHandler are deliberately absent: advertising
        // those reverses the direction of the contract and makes plug-ins enable features
        // whose corresponding plug-in interface the host may never query.
        let bytes = std::slice::from_raw_parts(iid as *const u8, 16);
        let supported = [
            &IConnectionPoint::IID,
            &IMidiMapping::IID,
            &IMidiMapping2::IID,
            &IMidiLearn2::IID,
            &IKeyswitchController::IID,
            &IUnitInfo::IID,
            &IProgramListData::IID,
            &IUnitData::IID,
            &IEditControllerHostEditing::IID,
            &IMidiLearn::IID,
            &IAutomationState::IID,
            &INoteExpressionController::IID,
            &IPlugViewContentScaleSupport::IID,
            &IProcessContextRequirements::IID,
            &IPrefetchableSupport::IID,
            &IRemapParamID::IID,
            &IDataExchangeReceiver::IID,
        ];
        if supported.iter().any(|supported| bytes == &supported[..]) {
            kResultTrue
        } else {
            kResultFalse
        }
    }
}

impl IDataExchangeHandlerTrait for HostApplication {
    unsafe fn openQueue(
        &self,
        processor: *mut IAudioProcessor,
        block_size: u32,
        num_blocks: u32,
        alignment: u32,
        user_context_id: u32,
        out_id: *mut u32,
    ) -> tresult {
        self.data_exchange.open_queue(
            processor,
            block_size,
            num_blocks,
            alignment,
            user_context_id,
            out_id,
        )
    }

    unsafe fn closeQueue(&self, queue_id: u32) -> tresult {
        self.data_exchange.close_queue(queue_id)
    }

    unsafe fn lockBlock(
        &self,
        queue_id: u32,
        block: *mut vst3::Steinberg::Vst::DataExchangeBlock,
    ) -> tresult {
        self.data_exchange.lock_block(queue_id, block)
    }

    unsafe fn freeBlock(&self, queue_id: u32, block_id: u32, send_to_controller: TBool) -> tresult {
        self.data_exchange
            .free_block(queue_id, block_id, send_to_controller != 0)
    }
}

impl IHostApplicationTrait for HostApplication {
    unsafe fn getName(&self, name: *mut String128) -> tresult {
        if name.is_null() {
            return kResultFalse;
        }
        let dst = &mut *name;
        let mut i = 0;
        for ch in "vst3-host".encode_utf16() {
            if i + 1 >= dst.len() {
                break;
            }
            dst[i] = ch;
            i += 1;
        }
        dst[i] = 0;
        kResultOk
    }

    unsafe fn createInstance(
        &self,
        cid: *mut TUID,
        iid: *mut TUID,
        obj: *mut *mut std::ffi::c_void,
    ) -> tresult {
        // Vend the host-created objects plugins ask for (the SDK's HostApplication does
        // this): IMessage and IAttributeList, used to pass data between a plugin's
        // component and controller halves. Anything else fails cleanly.
        if obj.is_null() || cid.is_null() || iid.is_null() {
            return kInvalidArgument;
        }
        *obj = ptr::null_mut();

        // IMessage and IAttributeList use their interface UID as their host-created class UID.
        // Honour both inputs: returning an IMessage pointer for an unrelated requested IID is
        // a COM type confusion bug even when the class id itself is valid.
        let cid_bytes = std::slice::from_raw_parts(cid as *const u8, 16);
        let iid_bytes = std::slice::from_raw_parts(iid as *const u8, 16);
        let matches =
            |expected: &[u8; 16]| cid_bytes == &expected[..] && iid_bytes == &expected[..];

        if matches(&IMessage::IID) {
            if let Some(p) = create_host_message().to_com_ptr::<IMessage>() {
                *obj = p.into_raw() as *mut std::ffi::c_void;
                return kResultTrue;
            }
        } else if matches(&IAttributeList::IID) {
            if let Some(p) = create_host_attribute_list().to_com_ptr::<IAttributeList>() {
                *obj = p.into_raw() as *mut std::ffi::c_void;
                return kResultTrue;
            }
        }
        kNoInterface
    }
}

impl IProgressTrait for ComponentHandler {
    unsafe fn start(
        &self,
        r#type: IProgress_::ProgressType,
        optional_description: *const tchar,
        out_id: *mut IProgress_::ID,
    ) -> tresult {
        if out_id.is_null() {
            return kInvalidArgument;
        }
        let description = if optional_description.is_null() {
            None
        } else {
            const MAX_PROGRESS_DESCRIPTION_UNITS: usize = 1024;
            let mut units = Vec::with_capacity(64);
            for index in 0..MAX_PROGRESS_DESCRIPTION_UNITS {
                let unit = *optional_description.add(index);
                if unit == 0 {
                    break;
                }
                units.push(unit);
            }
            if units.len() == MAX_PROGRESS_DESCRIPTION_UNITS {
                return kInvalidArgument;
            }
            Some(String::from_utf16_lossy(&units))
        };
        let kind = match r#type {
            IProgress_::ProgressType_::AsyncStateRestoration => {
                crate::plugin::ProgressKind::AsyncStateRestoration
            }
            IProgress_::ProgressType_::UIBackgroundTask => {
                crate::plugin::ProgressKind::UiBackgroundTask
            }
            other => crate::plugin::ProgressKind::Other(other),
        };

        let mut state = self
            .progress
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut notifications = self
            .notifications
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if notifications.len() >= MAX_HOST_NOTIFICATIONS
            || state.active.len() >= MAX_HOST_NOTIFICATIONS
        {
            return kResultFalse;
        }
        let id = state.next_id;
        state.next_id = state.next_id.checked_add(1).unwrap_or(1);
        state.active.insert(id);
        notifications.push(crate::plugin::HostNotification::ProgressStarted {
            id,
            kind,
            description,
        });
        *out_id = id;
        kResultOk
    }

    unsafe fn update(&self, id: IProgress_::ID, norm_value: ParamValue) -> tresult {
        let Some(value) = crate::plugin::ProgressValue::new(norm_value) else {
            return kInvalidArgument;
        };
        let state = self
            .progress
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut notifications = self
            .notifications
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if !state.active.contains(&id) || notifications.len() >= MAX_HOST_NOTIFICATIONS {
            return kResultFalse;
        }
        notifications.push(crate::plugin::HostNotification::ProgressUpdated { id, value });
        kResultOk
    }

    unsafe fn finish(&self, id: IProgress_::ID) -> tresult {
        let mut state = self
            .progress
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut notifications = self
            .notifications
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if !state.active.contains(&id) || notifications.len() >= MAX_HOST_NOTIFICATIONS {
            return kResultFalse;
        }
        state.active.remove(&id);
        notifications.push(crate::plugin::HostNotification::ProgressFinished { id });
        kResultOk
    }
}

/// Create a host-application context to pass to `IComponent::initialize`.
pub fn create_host_application() -> ComWrapper<HostApplication> {
    ComWrapper::new(HostApplication::default())
}

/// Log the first dropped message, then every `DROP_LOG_INTERVAL`-th one. A plugin that
/// notifies from its processor thread does so per block, so logging unconditionally would
/// emit thousands of lines a second.
const DROP_LOG_INTERVAL: u64 = 256;

/// How many off-thread messages one direction holds for the control thread.
const MAX_QUEUED_MESSAGES: usize = 256;

/// Maximum total snapshotted payload bytes queued per direction across all pending off-thread
/// messages. Bounds memory even when a plugin emits large binary payloads without the host
/// pumping `service_host_requests`.
const MAX_QUEUED_MESSAGE_BYTES: usize = 512 * 1024;

/// Maximum payload bytes copied for a single off-thread message snapshot. Prevents a single
/// huge binary attribute from stalling a realtime callback or monopolizing the queue budget.
const MAX_MESSAGE_SNAPSHOT_BYTES: usize = 64 * 1024;

/// Maximum attribute entries copied for a single off-thread message snapshot, bounding
/// iteration and allocation work on the sending thread.
const MAX_MESSAGE_ATTRIBUTES: usize = 64;

/// Maximum byte length of a snapshotted message ID (excluding NUL terminator).
const MAX_MESSAGE_ID_BYTES: usize = 256;

/// Steady-state byte capacity kept when recycling delivered snapshot buffers on the control
/// thread, so one-off large messages do not pin 64 KiB in every spare slot indefinitely.
const MAX_SPARE_SNAPSHOT_CAPACITY: usize = 4 * 1024;

/// Diagnostic counters for off-thread `IConnectionPoint::notify` handling.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ConnectionMessageStats {
    /// Off-thread messages accepted into the bounded control-thread queue.
    pub queued: u64,
    /// Queued off-thread messages delivered to the destination on the control thread.
    pub delivered: u64,
    /// Off-thread messages rejected because they were not host-created (`IAttributeList`
    /// cannot enumerate keys on plugin-owned `IMessage` implementations).
    pub dropped_unsupported: u64,
    /// Off-thread messages rejected because a non-waiting `try_lock` observed contention,
    /// avoiding blocking a realtime thread.
    pub dropped_contended: u64,
    /// Off-thread messages rejected because their ID, attribute count, or total payload
    /// exceeded the snapshot bounds.
    pub dropped_oversized: u64,
    /// Off-thread messages rejected because the queue hit [`MAX_QUEUED_MESSAGES`] or
    /// [`MAX_QUEUED_MESSAGE_BYTES`].
    pub dropped_full: u64,
    /// Off-thread messages rejected after the connection was closed/disconnected.
    pub dropped_closed: u64,
    /// Already-queued off-thread messages discarded when the connection closed before pump.
    pub discarded_on_close: u64,
}

impl ConnectionMessageStats {
    /// Total rejected off-thread messages across all failure categories.
    pub fn total_dropped(&self) -> u64 {
        self.dropped_unsupported
            .saturating_add(self.dropped_contended)
            .saturating_add(self.dropped_oversized)
            .saturating_add(self.dropped_full)
            .saturating_add(self.dropped_closed)
    }

    fn saturating_add(self, other: Self) -> Self {
        Self {
            queued: self.queued.saturating_add(other.queued),
            delivered: self.delivered.saturating_add(other.delivered),
            dropped_unsupported: self
                .dropped_unsupported
                .saturating_add(other.dropped_unsupported),
            dropped_contended: self
                .dropped_contended
                .saturating_add(other.dropped_contended),
            dropped_oversized: self
                .dropped_oversized
                .saturating_add(other.dropped_oversized),
            dropped_full: self.dropped_full.saturating_add(other.dropped_full),
            dropped_closed: self.dropped_closed.saturating_add(other.dropped_closed),
            discarded_on_close: self
                .discarded_on_close
                .saturating_add(other.discarded_on_close),
        }
    }
}

#[derive(Default)]
struct ConnectionMessageCounters {
    queued: AtomicU64,
    delivered: AtomicU64,
    dropped_unsupported: AtomicU64,
    dropped_contended: AtomicU64,
    dropped_oversized: AtomicU64,
    dropped_full: AtomicU64,
    dropped_closed: AtomicU64,
    discarded_on_close: AtomicU64,
}

impl ConnectionMessageCounters {
    fn snapshot(&self) -> ConnectionMessageStats {
        ConnectionMessageStats {
            queued: self.queued.load(Ordering::Relaxed),
            delivered: self.delivered.load(Ordering::Relaxed),
            dropped_unsupported: self.dropped_unsupported.load(Ordering::Relaxed),
            dropped_contended: self.dropped_contended.load(Ordering::Relaxed),
            dropped_oversized: self.dropped_oversized.load(Ordering::Relaxed),
            dropped_full: self.dropped_full.load(Ordering::Relaxed),
            dropped_closed: self.dropped_closed.load(Ordering::Relaxed),
            discarded_on_close: self.discarded_on_close.load(Ordering::Relaxed),
        }
    }
}

/// Non-waiting mutex acquisition that recovers poisoned locks (matching host conventions)
/// while returning `None` immediately on contention so realtime callbacks never stall.
fn try_lock_or_recover<T>(mutex: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    match mutex.try_lock() {
        Ok(guard) => Some(guard),
        Err(TryLockError::Poisoned(poison)) => Some(poison.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

/// Host-side connection point which prevents processor-thread messages from invoking the
/// controller directly.
///
/// # Which thread is the "UI thread"
///
/// The gate is `ConnectionPair::connect`'s calling thread — in practice the thread that
/// loaded the plugin, because the pair is built during load. That matches this library's
/// documented threading model: `load_plugin`, `open_editor` and every controller call belong
/// on the host's GUI thread (see `docs/explanation/threading.md`). Load on a worker thread
/// and the gate follows that worker, not your GUI thread.
///
/// # Messages sent from another thread
///
/// VST3 requires `notify` on the UI thread, but plugins send from their processor thread or a
/// worker of their own (LSP Plugins reports its latency that way). Such a message is copied
/// into a compact, flat snapshot — its id and attributes, so a plugin reusing or mutating the
/// message object for its next send does no harm — and pushed into a lock-free bounded queue;
/// [`ConnectionPair::deliver_queued`] reconstructs and delivers the copies on the control
/// thread, from `service_host_requests`, recycling the snapshot buffers for steady-state
/// reuse. `notify` returns `kResultOk` for a queued message.
///
/// The off-thread path never waits on a mutex (`try_lock` only) and validates size limits
/// before copying. A message is **rejected** (`kResultFalse`), counted
/// ([`ConnectionPair::dropped_message_count`], [`ConnectionPair::stats`]), and logged
/// rate-limited when:
/// - it is an `IMessage` the plugin implemented itself: `IAttributeList` cannot enumerate its
///   keys, so only a message from the host's own `createInstance` can be copied;
/// - a non-waiting `try_lock` hits contention on the message registry or message contents;
/// - the message exceeds [`MAX_MESSAGE_ID_BYTES`], [`MAX_MESSAGE_ATTRIBUTES`], or
///   [`MAX_MESSAGE_SNAPSHOT_BYTES`];
/// - the queue already holds [`MAX_QUEUED_MESSAGES`] or would exceed
///   [`MAX_QUEUED_MESSAGE_BYTES`];
/// - the connection has already been disconnected.
pub struct ConnectionProxy {
    destination: Mutex<Option<ComPtr<IConnectionPoint>>>,
    control_thread: ThreadId,
    /// Cleared on disconnect so off-thread producers stop queueing and delivery stops
    /// immediately even if disconnect is triggered re-entrantly during `notify`.
    active: AtomicBool,
    /// Lock-free bounded FIFO of off-thread snapshots waiting for [`Self::deliver_queued`].
    pending: ArrayQueue<MessageSnapshot>,
    /// Total accounted payload bytes currently held inside `pending`.
    pending_bytes: AtomicUsize,
    /// Recycled snapshot storage returned by the control thread to minimize steady-state
    /// allocations on off-thread sends.
    spare: ArrayQueue<MessageSnapshot>,
    /// Aggregate count of rejected off-thread messages (kept in sync with `counters`).
    dropped: AtomicU64,
    /// Detailed per-reason counters.
    counters: ConnectionMessageCounters,
    /// Which direction this proxy carries, for the drop log ("component→controller").
    direction: &'static str,
}

impl ConnectionProxy {
    fn new(
        destination: ComPtr<IConnectionPoint>,
        control_thread: ThreadId,
        direction: &'static str,
    ) -> Self {
        Self {
            destination: Mutex::new(Some(destination)),
            control_thread,
            active: AtomicBool::new(true),
            pending: ArrayQueue::new(MAX_QUEUED_MESSAGES),
            pending_bytes: AtomicUsize::new(0),
            spare: ArrayQueue::new(MAX_QUEUED_MESSAGES),
            dropped: AtomicU64::new(0),
            counters: ConnectionMessageCounters::default(),
            direction,
        }
    }

    /// Pre-allocate recycled snapshot slots so hard-realtime callbacks can snapshot
    /// off-thread messages without allocating on the first burst.
    #[cfg(test)]
    fn reserve_off_thread_snapshots(&self, count: usize, bytes_per_snapshot: usize) {
        let count = count.min(MAX_QUEUED_MESSAGES);
        let bytes = bytes_per_snapshot.min(MAX_MESSAGE_SNAPSHOT_BYTES);
        for _ in 0..count {
            if self
                .spare
                .push(MessageSnapshot::with_capacity(
                    MAX_MESSAGE_ATTRIBUTES,
                    bytes,
                ))
                .is_err()
            {
                break;
            }
        }
    }

    fn clear(&self) {
        // SeqCst pairs with the post-push fence/load in `enqueue` so a concurrent off-thread
        // push is either observed and drained here or observes `active == false` and drains
        // itself.
        self.active.store(false, Ordering::SeqCst);
        self.destination
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        self.discard_pending(true);
    }

    fn discard_pending(&self, shrink_for_reuse: bool) -> usize {
        let mut discarded = 0usize;
        while let Some(snapshot) = self.pending.pop() {
            self.pending_bytes
                .fetch_sub(snapshot.payload_bytes, Ordering::AcqRel);
            self.counters
                .discarded_on_close
                .fetch_add(1, Ordering::Relaxed);
            discarded += 1;
            if shrink_for_reuse {
                self.recycle_snapshot_control_thread(snapshot);
            } else {
                self.recycle_snapshot_off_thread(snapshot);
            }
        }
        discarded
    }

    fn recycle_snapshot_control_thread(&self, mut snapshot: MessageSnapshot) {
        snapshot.clear_for_reuse();
        let _ = self.spare.push(snapshot);
    }

    fn recycle_snapshot_off_thread(&self, mut snapshot: MessageSnapshot) {
        snapshot.clear_keeping_capacity();
        let _ = self.spare.push(snapshot);
    }

    /// Reserve `bytes` against [`MAX_QUEUED_MESSAGE_BYTES`], returning `true` on success.
    fn try_reserve_pending_bytes(&self, bytes: usize) -> bool {
        let mut current = self.pending_bytes.load(Ordering::Acquire);
        loop {
            let Some(next) = current
                .checked_add(bytes)
                .filter(|next| *next <= MAX_QUEUED_MESSAGE_BYTES)
            else {
                return false;
            };
            match self.pending_bytes.compare_exchange_weak(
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

    /// Count a lost message and log the first one plus every [`DROP_LOG_INTERVAL`]-th one.
    fn record_drop(&self, category: &AtomicU64, reason: &str) -> tresult {
        category.fetch_add(1, Ordering::Relaxed);
        let count = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
        if count == 1 || count % DROP_LOG_INTERVAL == 0 {
            log::warn!(
                "ConnectionProxy ({}): dropped an IConnectionPoint::notify message \
                 ({count} so far): {reason}",
                self.direction
            );
        }
        kResultFalse
    }

    /// How many messages this proxy has lost (see the type docs for when).
    fn dropped_message_count(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    fn stats(&self) -> ConnectionMessageStats {
        self.counters.snapshot()
    }

    #[cfg(test)]
    fn pending_bytes(&self) -> usize {
        self.pending_bytes.load(Ordering::Acquire)
    }

    /// Copy an off-thread message into the bounded lock-free queue without blocking.
    fn enqueue(&self, message: *mut IMessage) -> tresult {
        if !self.active.load(Ordering::Acquire) {
            return self.record_drop(
                &self.counters.dropped_closed,
                "the connection has already been disconnected",
            );
        }
        if self.pending.is_full() {
            return self.record_drop(
                &self.counters.dropped_full,
                "the off-thread message queue is full; is the host calling \
                 service_host_requests on the control thread?",
            );
        }

        let target = self.spare.pop().unwrap_or_default();
        let snapshot = match try_snapshot_host_message(message, target, |bytes| {
            self.try_reserve_pending_bytes(bytes)
        }) {
            Ok(snapshot) => snapshot,
            Err((rejection, unused)) => {
                self.recycle_snapshot_off_thread(unused);
                return match rejection {
                    SnapshotRejection::Unsupported => self.record_drop(
                        &self.counters.dropped_unsupported,
                        "the plugin sent it off the UI thread as an IMessage it implemented \
                         itself, which the host cannot copy for later delivery",
                    ),
                    SnapshotRejection::Contended => self.record_drop(
                        &self.counters.dropped_contended,
                        "non-waiting snapshot lock was contended on a realtime/worker thread",
                    ),
                    SnapshotRejection::Oversized => self.record_drop(
                        &self.counters.dropped_oversized,
                        "the off-thread message exceeded the snapshot payload or attribute cap",
                    ),
                    SnapshotRejection::QueueBytesFull => self.record_drop(
                        &self.counters.dropped_full,
                        "the off-thread message byte budget is full; is the host calling \
                         service_host_requests on the control thread?",
                    ),
                };
            }
        };

        let bytes = snapshot.payload_bytes;
        if !self.active.load(Ordering::Acquire) {
            self.pending_bytes.fetch_sub(bytes, Ordering::AcqRel);
            self.recycle_snapshot_off_thread(snapshot);
            return self.record_drop(
                &self.counters.dropped_closed,
                "the connection closed while snapshotting the message",
            );
        }
        if let Err(snapshot) = self.pending.push(snapshot) {
            self.pending_bytes.fetch_sub(bytes, Ordering::AcqRel);
            self.recycle_snapshot_off_thread(snapshot);
            return self.record_drop(
                &self.counters.dropped_full,
                "the off-thread message queue filled concurrently",
            );
        }

        // Dekker barrier pairing with `clear()`'s `active.store(false, SeqCst)` +
        // `discard_pending()` so a late push cannot remain stranded in `pending` after close.
        std::sync::atomic::fence(Ordering::SeqCst);
        if !self.active.load(Ordering::Acquire) {
            // `discard_pending` already increments `discarded_on_close` for each message it
            // drains (and `clear()` incremented `discarded_on_close` if it won the pop race),
            // so do not double-count into `dropped_closed`.
            let _ = self.discard_pending(false);
            return kResultFalse;
        }

        self.counters.queued.fetch_add(1, Ordering::Relaxed);
        kResultOk
    }

    /// Forward a message to the destination. Call only on the control thread.
    unsafe fn forward(&self, message: *mut IMessage) -> tresult {
        // Clone under the lock, then release it before calling plugin code. `notify` is allowed
        // to re-enter the host (including disconnect/teardown).
        let destination = self
            .destination
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        match destination {
            Some(destination) => destination.notify(message),
            None => kResultFalse,
        }
    }

    /// Deliver the messages queued so far to the destination; returns how many. Does nothing
    /// off the control thread. Messages queued while delivering wait for the next call, so a
    /// plugin that answers each message with another cannot keep this looping.
    fn deliver_queued(&self) -> usize {
        if thread::current().id() != self.control_thread {
            return 0;
        }
        let pending = self.pending.len();
        let mut delivered = 0;
        for _ in 0..pending {
            let Some(snapshot) = self.pending.pop() else {
                break;
            };
            self.pending_bytes
                .fetch_sub(snapshot.payload_bytes, Ordering::AcqRel);
            if !self.active.load(Ordering::Acquire) {
                self.counters
                    .discarded_on_close
                    .fetch_add(1, Ordering::Relaxed);
                self.recycle_snapshot_control_thread(snapshot);
                continue;
            }
            let destination = self
                .destination
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clone();
            let Some(destination) = destination else {
                self.counters
                    .discarded_on_close
                    .fetch_add(1, Ordering::Relaxed);
                self.recycle_snapshot_control_thread(snapshot);
                continue;
            };
            let message = create_host_message_from(&snapshot);
            self.recycle_snapshot_control_thread(snapshot);
            if let Some(message) = message.to_com_ptr::<IMessage>() {
                unsafe {
                    destination.notify(message.as_ptr());
                }
                self.counters.delivered.fetch_add(1, Ordering::Relaxed);
                delivered += 1;
            }
        }
        delivered
    }
}

impl Class for ConnectionProxy {
    type Interfaces = (IConnectionPoint,);
}

impl IConnectionPointTrait for ConnectionProxy {
    unsafe fn connect(&self, _other: *mut IConnectionPoint) -> tresult {
        // The endpoints are fixed by `ConnectionPair`; accepting an arbitrary replacement
        // would let a plugin bypass the thread gate.
        kResultFalse
    }

    unsafe fn disconnect(&self, _other: *mut IConnectionPoint) -> tresult {
        kResultFalse
    }

    unsafe fn notify(&self, message: *mut IMessage) -> tresult {
        if message.is_null() {
            return kResultFalse;
        }
        if thread::current().id() != self.control_thread {
            return self.enqueue(message);
        }
        self.forward(message)
    }
}

enum ConnectionMode {
    Proxy {
        component_to_controller: ComWrapper<ConnectionProxy>,
        controller_to_component: ComWrapper<ConnectionProxy>,
    },
    /// Endpoints connected directly (`component.connect(controller)` and
    /// `controller.connect(component)`), opted into via [`ConnectionPolicy::Direct`].
    Direct,
}

/// The connection between a separate component and edit controller.
///
/// By default ([`ConnectionPolicy::Proxy`]), both directions are gated through host
/// [`ConnectionProxy`] objects bound to the thread that called [`Self::connect`].
/// [`ConnectionPolicy::Direct`] connects the plugin's endpoints directly for bridges or
/// plugins (such as dual-component plugins under `yabridge`) whose `IConnectionPoint::connect`
/// runs C++ `dynamic_cast` on the peer pointer and crashes on Rust COM vtables without C++
/// RTTI.
pub struct ConnectionPair {
    component: ComPtr<IConnectionPoint>,
    controller: ComPtr<IConnectionPoint>,
    mode: ConnectionMode,
    component_connected: AtomicBool,
    controller_connected: AtomicBool,
}

impl ConnectionPair {
    /// Connect both directions using the default [`ConnectionPolicy::Proxy`], rolling the
    /// first direction back if the second fails.
    #[cfg(test)]
    pub unsafe fn connect(
        component: ComPtr<IConnectionPoint>,
        controller: ComPtr<IConnectionPoint>,
    ) -> Option<Self> {
        Self::connect_with_policy(component, controller, ConnectionPolicy::Proxy)
    }

    /// Connect both directions according to `policy`, rolling the first direction back if the
    /// second fails.
    pub unsafe fn connect_with_policy(
        component: ComPtr<IConnectionPoint>,
        controller: ComPtr<IConnectionPoint>,
        policy: ConnectionPolicy,
    ) -> Option<Self> {
        match policy {
            ConnectionPolicy::Proxy => {
                let control_thread = thread::current().id();
                let component_to_controller = ComWrapper::new(ConnectionProxy::new(
                    controller.clone(),
                    control_thread,
                    "component→controller",
                ));
                let controller_to_component = ComWrapper::new(ConnectionProxy::new(
                    component.clone(),
                    control_thread,
                    "controller→component",
                ));
                let component_proxy = component_to_controller.to_com_ptr::<IConnectionPoint>()?;
                let controller_proxy = controller_to_component.to_com_ptr::<IConnectionPoint>()?;

                let component_result = component.connect(component_proxy.as_ptr());
                if component_result != kResultOk && component_result != kResultTrue {
                    component_to_controller.clear();
                    controller_to_component.clear();
                    log::warn!("component refused host connection proxy: {component_result:#x}");
                    return None;
                }

                let controller_result = controller.connect(controller_proxy.as_ptr());
                if controller_result != kResultOk && controller_result != kResultTrue {
                    component_to_controller.clear();
                    controller_to_component.clear();
                    component.disconnect(component_proxy.as_ptr());
                    log::warn!(
                        "controller refused host connection proxy; rolled component connection \
                         back: {controller_result:#x}"
                    );
                    return None;
                }

                Some(Self {
                    component,
                    controller,
                    mode: ConnectionMode::Proxy {
                        component_to_controller,
                        controller_to_component,
                    },
                    component_connected: AtomicBool::new(true),
                    controller_connected: AtomicBool::new(true),
                })
            }
            ConnectionPolicy::Direct => {
                let component_result = component.connect(controller.as_ptr());
                if component_result != kResultOk && component_result != kResultTrue {
                    log::warn!(
                        "component refused direct controller connection: {component_result:#x}"
                    );
                    return None;
                }

                let controller_result = controller.connect(component.as_ptr());
                if controller_result != kResultOk && controller_result != kResultTrue {
                    component.disconnect(controller.as_ptr());
                    log::warn!(
                        "controller refused direct component connection; rolled component \
                         connection back: {controller_result:#x}"
                    );
                    return None;
                }

                Some(Self {
                    component,
                    controller,
                    mode: ConnectionMode::Direct,
                    component_connected: AtomicBool::new(true),
                    controller_connected: AtomicBool::new(true),
                })
            }
        }
    }

    /// Messages both directions have lost: off-thread ones that were unsupported, contended,
    /// oversized, refused by a full queue/byte budget, or sent after close.
    ///
    /// Always `0` for [`ConnectionPolicy::Direct`].
    pub fn dropped_message_count(&self) -> u64 {
        match &self.mode {
            ConnectionMode::Proxy {
                component_to_controller,
                controller_to_component,
            } => component_to_controller
                .dropped_message_count()
                .saturating_add(controller_to_component.dropped_message_count()),
            ConnectionMode::Direct => 0,
        }
    }

    /// Combined off-thread message statistics across both directions.
    pub fn stats(&self) -> ConnectionMessageStats {
        match &self.mode {
            ConnectionMode::Proxy {
                component_to_controller,
                controller_to_component,
            } => component_to_controller
                .stats()
                .saturating_add(controller_to_component.stats()),
            ConnectionMode::Direct => ConnectionMessageStats::default(),
        }
    }

    /// Deliver the messages the plugin sent off the control thread, in both directions;
    /// returns how many. Call on the control thread (the thread [`Self::connect_with_policy`]
    /// ran on); anywhere else it does nothing. Always `0` for [`ConnectionPolicy::Direct`].
    pub fn deliver_queued(&self) -> usize {
        match &self.mode {
            ConnectionMode::Proxy {
                component_to_controller,
                controller_to_component,
            } => component_to_controller
                .deliver_queued()
                .saturating_add(controller_to_component.deliver_queued()),
            ConnectionMode::Direct => 0,
        }
    }

    /// Disconnect both plugin endpoints, passing back the exact peer pointer each endpoint
    /// was connected to. Safe to call more than once.
    pub unsafe fn disconnect(&self) {
        match &self.mode {
            ConnectionMode::Proxy {
                component_to_controller,
                controller_to_component,
            } => {
                if self.component_connected.swap(false, Ordering::AcqRel) {
                    if let Some(proxy) = component_to_controller.as_com_ref::<IConnectionPoint>() {
                        self.component.disconnect(proxy.as_ptr());
                    }
                }
                if self.controller_connected.swap(false, Ordering::AcqRel) {
                    if let Some(proxy) = controller_to_component.as_com_ref::<IConnectionPoint>() {
                        self.controller.disconnect(proxy.as_ptr());
                    }
                }
                component_to_controller.clear();
                controller_to_component.clear();
            }
            ConnectionMode::Direct => {
                if self.component_connected.swap(false, Ordering::AcqRel) {
                    self.component.disconnect(self.controller.as_ptr());
                }
                if self.controller_connected.swap(false, Ordering::AcqRel) {
                    self.controller.disconnect(self.component.as_ptr());
                }
            }
        }
    }
}

impl Drop for ConnectionPair {
    fn drop(&mut self) {
        // A closing summary, so the drops are visible even to a host that never polls the
        // counter. The per-drop log is rate-limited and easy to miss in a long session.
        let stats = self.stats();
        let dropped = stats.total_dropped().max(self.dropped_message_count());
        if dropped > 0 {
            log::warn!(
                "ConnectionPair: {dropped} component↔controller message(s) were dropped over \
                 this plugin's lifetime (unsupported={}, contended={}, oversized={}, full={}, \
                 closed={}, discarded_on_close={})",
                stats.dropped_unsupported,
                stats.dropped_contended,
                stats.dropped_oversized,
                stats.dropped_full,
                stats.dropped_closed,
                stats.discarded_on_close,
            );
        }
        unsafe {
            self.disconnect();
        }
    }
}

// A host-side IAttributeList: a typed key/value bag plugins use (via the host's
// createInstance) to pass data between their component and controller halves.
#[derive(Debug, Clone, PartialEq)]
enum AttrValue {
    Int(i64),
    Float(f64),
    /// UTF-16 (TChar) string, not null-terminated.
    Str(Vec<u16>),
    Bin(Vec<u8>),
}

/// Host implementation of `IAttributeList`.
#[derive(Default)]
pub struct HostAttributeList {
    attrs: Mutex<HashMap<String, AttrValue>>,
}

impl HostAttributeList {
    pub fn new() -> Self {
        Self::default()
    }

    // Safe inner API (also the unit-test surface).
    fn put(&self, key: String, value: AttrValue) {
        if let Ok(mut m) = self.attrs.lock() {
            m.insert(key, value);
        }
    }
    fn get_value(&self, key: &str) -> Option<AttrValue> {
        self.attrs.lock().ok().and_then(|m| m.get(key).cloned())
    }
}

/// Decode an `AttrID` (a C string) into an owned key.
unsafe fn attr_key(id: *const std::os::raw::c_char) -> String {
    if id.is_null() {
        return String::new();
    }
    CStr::from_ptr(id).to_string_lossy().into_owned()
}

impl Class for HostAttributeList {
    type Interfaces = (IAttributeList,);
}

impl IAttributeListTrait for HostAttributeList {
    unsafe fn setInt(&self, id: *const std::os::raw::c_char, value: i64) -> tresult {
        self.put(attr_key(id), AttrValue::Int(value));
        kResultOk
    }
    unsafe fn getInt(&self, id: *const std::os::raw::c_char, value: *mut i64) -> tresult {
        match self.get_value(&attr_key(id)) {
            Some(AttrValue::Int(v)) if !value.is_null() => {
                *value = v;
                kResultOk
            }
            _ => kResultFalse,
        }
    }
    unsafe fn setFloat(&self, id: *const std::os::raw::c_char, value: f64) -> tresult {
        self.put(attr_key(id), AttrValue::Float(value));
        kResultOk
    }
    unsafe fn getFloat(&self, id: *const std::os::raw::c_char, value: *mut f64) -> tresult {
        match self.get_value(&attr_key(id)) {
            Some(AttrValue::Float(v)) if !value.is_null() => {
                *value = v;
                kResultOk
            }
            _ => kResultFalse,
        }
    }
    unsafe fn setString(&self, id: *const std::os::raw::c_char, string: *const u16) -> tresult {
        if string.is_null() {
            return kResultFalse;
        }
        let mut buf = Vec::new();
        let mut p = string;
        while *p != 0 {
            buf.push(*p);
            p = p.add(1);
        }
        self.put(attr_key(id), AttrValue::Str(buf));
        kResultOk
    }
    unsafe fn getString(
        &self,
        id: *const std::os::raw::c_char,
        string: *mut u16,
        size_in_bytes: u32,
    ) -> tresult {
        if string.is_null() || size_in_bytes < 2 {
            return kInvalidArgument;
        }
        match self.get_value(&attr_key(id)) {
            Some(AttrValue::Str(v)) => {
                // Copy up to capacity-1 UTF-16 code units, then null-terminate.
                let cap_chars = (size_in_bytes as usize / 2) - 1;
                let n = v.len().min(cap_chars);
                for (i, &ch) in v.iter().take(n).enumerate() {
                    *string.add(i) = ch;
                }
                *string.add(n) = 0;
                kResultOk
            }
            _ => kResultFalse,
        }
    }
    unsafe fn setBinary(
        &self,
        id: *const std::os::raw::c_char,
        data: *const std::ffi::c_void,
        size_in_bytes: u32,
    ) -> tresult {
        if data.is_null() {
            return kResultFalse;
        }
        let bytes = std::slice::from_raw_parts(data as *const u8, size_in_bytes as usize).to_vec();
        self.put(attr_key(id), AttrValue::Bin(bytes));
        kResultOk
    }
    unsafe fn getBinary(
        &self,
        id: *const std::os::raw::c_char,
        data: *mut *const std::ffi::c_void,
        size_in_bytes: *mut u32,
    ) -> tresult {
        // Note: returns a pointer into the stored buffer; valid until the entry is
        // replaced. VST3 plugins read it synchronously during init, which is safe here.
        if data.is_null() || size_in_bytes.is_null() {
            return kResultFalse;
        }
        if let Ok(m) = self.attrs.lock() {
            if let Some(AttrValue::Bin(v)) = m.get(&attr_key(id)) {
                *data = v.as_ptr() as *const std::ffi::c_void;
                *size_in_bytes = v.len() as u32;
                return kResultOk;
            }
        }
        kResultFalse
    }
}

/// Create a host attribute list.
pub fn create_host_attribute_list() -> ComWrapper<HostAttributeList> {
    ComWrapper::new(HostAttributeList::new())
}

/// The contents of a [`HostMessage`]: its id and attribute list.
struct MessageData {
    id: Mutex<Option<std::ffi::CString>>,
    attributes: ComWrapper<HostAttributeList>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum SnapshotValue {
    Int(i64),
    Float(f64),
    /// Byte slice in `MessageSnapshot::bytes` storing native-endian `u16` code units.
    Str {
        offset: usize,
        len: usize,
    },
    /// Byte slice in `MessageSnapshot::bytes` storing raw binary data.
    Bin {
        offset: usize,
        len: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct SnapshotAttr {
    key_offset: usize,
    key_len: usize,
    value: SnapshotValue,
}

/// Compact, owned snapshot of a [`HostMessage`]'s id and attributes, stored in a single flat
/// byte arena so off-thread queuing avoids per-attribute heap allocations and can recycle
/// buffers across sends. Holds no COM pointers, so it crosses threads safely.
#[derive(Debug, Default)]
struct MessageSnapshot {
    has_id: bool,
    id_len: usize,
    attrs: Vec<SnapshotAttr>,
    bytes: Vec<u8>,
    payload_bytes: usize,
}

impl MessageSnapshot {
    #[cfg(test)]
    fn with_capacity(attr_capacity: usize, byte_capacity: usize) -> Self {
        Self {
            has_id: false,
            id_len: 0,
            attrs: Vec::with_capacity(attr_capacity),
            bytes: Vec::with_capacity(byte_capacity),
            payload_bytes: 0,
        }
    }

    fn clear_keeping_capacity(&mut self) {
        self.has_id = false;
        self.id_len = 0;
        self.attrs.clear();
        self.bytes.clear();
        self.payload_bytes = 0;
    }

    fn clear_for_reuse(&mut self) {
        self.clear_keeping_capacity();
        if self.bytes.capacity() > MAX_SPARE_SNAPSHOT_CAPACITY {
            self.bytes.shrink_to(MAX_SPARE_SNAPSHOT_CAPACITY);
        }
        if self.attrs.capacity() > MAX_MESSAGE_ATTRIBUTES {
            self.attrs.shrink_to(MAX_MESSAGE_ATTRIBUTES);
        }
    }

    fn fill_from(
        &mut self,
        id: Option<&std::ffi::CString>,
        attrs: &HashMap<String, AttrValue>,
        payload_bytes: usize,
        raw_bytes: usize,
    ) {
        self.clear_keeping_capacity();
        if self.attrs.capacity() < attrs.len() {
            self.attrs.reserve(attrs.len() - self.attrs.len());
        }
        if self.bytes.capacity() < raw_bytes {
            self.bytes.reserve(raw_bytes - self.bytes.len());
        }
        if let Some(id) = id {
            let id_bytes = id.as_bytes();
            self.has_id = true;
            self.id_len = id_bytes.len();
            self.bytes.extend_from_slice(id_bytes);
        }
        for (key, value) in attrs {
            let key_offset = self.bytes.len();
            self.bytes.extend_from_slice(key.as_bytes());
            let value = match value {
                AttrValue::Int(v) => SnapshotValue::Int(*v),
                AttrValue::Float(v) => SnapshotValue::Float(*v),
                AttrValue::Str(units) => {
                    let offset = self.bytes.len();
                    for &unit in units {
                        self.bytes.extend_from_slice(&unit.to_ne_bytes());
                    }
                    SnapshotValue::Str {
                        offset,
                        len: units.len() * 2,
                    }
                }
                AttrValue::Bin(data) => {
                    let offset = self.bytes.len();
                    self.bytes.extend_from_slice(data);
                    SnapshotValue::Bin {
                        offset,
                        len: data.len(),
                    }
                }
            };
            self.attrs.push(SnapshotAttr {
                key_offset,
                key_len: key.len(),
                value,
            });
        }
        self.payload_bytes = payload_bytes;
    }
}

enum SnapshotRejection {
    Unsupported,
    Contended,
    Oversized,
    QueueBytesFull,
}

/// Validate bounds and compute `(accounted_payload_bytes, raw_arena_bytes)` before copying or
/// allocating anything. Returns `None` if any snapshot bound is exceeded.
fn measure_snapshot(
    id: Option<&std::ffi::CString>,
    attrs: &HashMap<String, AttrValue>,
) -> Option<(usize, usize)> {
    let id_len = id.map_or(0, |s| s.as_bytes().len());
    if id_len > MAX_MESSAGE_ID_BYTES || attrs.len() > MAX_MESSAGE_ATTRIBUTES {
        return None;
    }
    let mut payload_bytes = id_len;
    let mut raw_bytes = id_len;
    for (key, value) in attrs {
        let (val_accounted, val_raw) = match value {
            AttrValue::Int(_) | AttrValue::Float(_) => (8, 0),
            AttrValue::Str(units) => {
                let len = units.len().checked_mul(2)?;
                (len, len)
            }
            AttrValue::Bin(data) => (data.len(), data.len()),
        };
        payload_bytes = payload_bytes
            .checked_add(key.len())?
            .checked_add(val_accounted)?;
        raw_bytes = raw_bytes.checked_add(key.len())?.checked_add(val_raw)?;
        if payload_bytes > MAX_MESSAGE_SNAPSHOT_BYTES {
            return None;
        }
    }
    Some((payload_bytes, raw_bytes))
}

/// Private host-internal COM interface implemented only by [`HostMessage`].
///
/// Using a private IID with COM `queryInterface` lets off-thread `ConnectionProxy::notify`
/// identify host-created messages and obtain `&MessageData` in O(1) with zero global locks
/// and zero cross-plugin contention, while cleanly rejecting foreign `IMessage`
/// implementations (`queryInterface` returns `kNoInterface`).
#[repr(C)]
#[derive(Copy, Clone)]
pub struct IHostMessageInternal {
    vtbl: *const IHostMessageInternalVtbl,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct IHostMessageInternalVtbl {
    base: FUnknownVtbl,
    message_data:
        unsafe extern "system" fn(this: *mut IHostMessageInternal) -> *const std::ffi::c_void,
}

unsafe impl vst3::com_scrape_types::Inherits<FUnknown> for IHostMessageInternal {}

impl vst3::com_scrape_types::Unknown for IHostMessageInternal {
    #[inline]
    unsafe fn query_interface(
        this: *mut Self,
        iid: &vst3::com_scrape_types::Guid,
    ) -> Option<*mut std::ffi::c_void> {
        let mut obj = ptr::null_mut();
        let res = ((*(*this).vtbl).base.queryInterface)(
            this as *mut FUnknown,
            iid.as_ptr() as *const TUID,
            &mut obj,
        );
        (res == kResultOk).then_some(obj)
    }

    #[inline]
    unsafe fn add_ref(this: *mut Self) -> usize {
        ((*(*this).vtbl).base.addRef)(this as *mut FUnknown) as usize
    }

    #[inline]
    unsafe fn release(this: *mut Self) -> usize {
        ((*(*this).vtbl).base.release)(this as *mut FUnknown) as usize
    }
}

unsafe impl Interface for IHostMessageInternal {
    type Vtbl = IHostMessageInternalVtbl;
    // Host-internal UUID; never published to plugins.
    const IID: vst3::com_scrape_types::Guid = [
        0x7a, 0x3f, 0xc2, 0x91, 0x4e, 0x18, 0x4b, 0x0d, 0x9c, 0x65, 0x2a, 0xe1, 0x87, 0x54, 0xd3,
        0x0b,
    ];

    #[inline]
    fn inherits(iid: &vst3::com_scrape_types::Guid) -> bool {
        iid == &Self::IID || FUnknown::inherits(iid)
    }
}

trait HostMessageInternalTrait {
    fn message_data(&self) -> *const std::ffi::c_void;
}

impl IHostMessageInternal {
    const fn make_vtbl<C, W, const OFFSET: isize>() -> IHostMessageInternalVtbl
    where
        C: HostMessageInternalTrait + Class,
        W: vst3::com_scrape_types::Wrapper<C>,
    {
        unsafe extern "system" fn message_data<C, W, const OFFSET: isize>(
            this: *mut IHostMessageInternal,
        ) -> *const std::ffi::c_void
        where
            C: HostMessageInternalTrait + Class,
            W: vst3::com_scrape_types::Wrapper<C>,
        {
            let header_ptr =
                (this as *mut u8).offset(-OFFSET) as *mut vst3::com_scrape_types::Header<C>;
            let ptr = <W as vst3::com_scrape_types::Wrapper<C>>::data_from_header(header_ptr);
            (*ptr).message_data()
        }

        IHostMessageInternalVtbl {
            base: FUnknown::make_vtbl::<C, W, OFFSET>(),
            message_data: message_data::<C, W, OFFSET>,
        }
    }
}

unsafe impl<C, W, const OFFSET: isize> vst3::com_scrape_types::Construct<C, W, OFFSET>
    for IHostMessageInternal
where
    C: HostMessageInternalTrait + Class,
    W: vst3::com_scrape_types::Wrapper<C>,
{
    const OBJ: Self = IHostMessageInternal {
        vtbl: &Self::make_vtbl::<C, W, OFFSET>(),
    };
}

/// Host implementation of `IMessage` (an id + an attribute list), used for
/// component<->controller communication that plugins allocate via the host.
pub struct HostMessage {
    data: MessageData,
}

impl Default for HostMessage {
    fn default() -> Self {
        Self {
            data: MessageData {
                id: Mutex::new(None),
                attributes: create_host_attribute_list(),
            },
        }
    }
}

impl HostMessage {
    pub fn new() -> Self {
        Self::default()
    }

    fn from_snapshot(snapshot: &MessageSnapshot) -> Self {
        let message = Self::default();
        if snapshot.has_id {
            if let Ok(id) = std::ffi::CString::new(&snapshot.bytes[..snapshot.id_len]) {
                *message
                    .data
                    .id
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner()) = Some(id);
            }
        }
        let mut map = HashMap::with_capacity(snapshot.attrs.len());
        for attr in &snapshot.attrs {
            let Ok(key) = std::str::from_utf8(
                &snapshot.bytes[attr.key_offset..attr.key_offset + attr.key_len],
            ) else {
                continue;
            };
            let value = match attr.value {
                SnapshotValue::Int(v) => AttrValue::Int(v),
                SnapshotValue::Float(v) => AttrValue::Float(v),
                SnapshotValue::Str { offset, len } => {
                    let units = snapshot.bytes[offset..offset + len]
                        .chunks_exact(2)
                        .map(|pair| u16::from_ne_bytes([pair[0], pair[1]]))
                        .collect();
                    AttrValue::Str(units)
                }
                SnapshotValue::Bin { offset, len } => {
                    AttrValue::Bin(snapshot.bytes[offset..offset + len].to_vec())
                }
            };
            map.insert(key.to_owned(), value);
        }
        *message
            .data
            .attributes
            .attrs
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = map;
        message
    }
}

impl MessageData {
    fn try_snapshot_into<F>(
        &self,
        mut target: MessageSnapshot,
        reserve_budget: F,
    ) -> Result<MessageSnapshot, (SnapshotRejection, MessageSnapshot)>
    where
        F: FnOnce(usize) -> bool,
    {
        let Some(id_guard) = try_lock_or_recover(&self.id) else {
            return Err((SnapshotRejection::Contended, target));
        };
        let Some(attrs_guard) = try_lock_or_recover(&self.attributes.attrs) else {
            return Err((SnapshotRejection::Contended, target));
        };
        let Some((payload_bytes, raw_bytes)) = measure_snapshot(id_guard.as_ref(), &attrs_guard)
        else {
            return Err((SnapshotRejection::Oversized, target));
        };
        if !reserve_budget(payload_bytes) {
            return Err((SnapshotRejection::QueueBytesFull, target));
        }
        target.fill_from(id_guard.as_ref(), &attrs_guard, payload_bytes, raw_bytes);
        Ok(target)
    }
}

impl Class for HostMessage {
    type Interfaces = (IMessage, IHostMessageInternal);
}

impl HostMessageInternalTrait for HostMessage {
    fn message_data(&self) -> *const std::ffi::c_void {
        (&self.data as *const MessageData).cast()
    }
}

impl IMessageTrait for HostMessage {
    unsafe fn getMessageID(&self) -> FIDString {
        // Pointer to the stored id (valid until replaced); null if unset.
        if let Ok(g) = self.data.id.lock() {
            if let Some(ref s) = *g {
                return s.as_ptr();
            }
        }
        ptr::null()
    }
    unsafe fn setMessageID(&self, id: FIDString) {
        if id.is_null() {
            return;
        }
        let owned = CStr::from_ptr(id).to_owned();
        if let Ok(mut g) = self.data.id.lock() {
            *g = Some(owned);
        }
    }
    unsafe fn getAttributes(&self) -> *mut IAttributeList {
        // Borrowed pointer to the message's own attribute list (kept alive by `self`).
        self.data
            .attributes
            .as_com_ref::<IAttributeList>()
            .map(|p| p.as_ptr())
            .unwrap_or(ptr::null_mut())
    }
}

/// Create a host message.
pub fn create_host_message() -> ComWrapper<HostMessage> {
    ComWrapper::new(HostMessage::new())
}

/// Recreate a message from a snapshot, for delivery on the control thread.
fn create_host_message_from(snapshot: &MessageSnapshot) -> ComWrapper<HostMessage> {
    ComWrapper::new(HostMessage::from_snapshot(snapshot))
}

/// Non-waiting bounded copy of `message` if it is a live [`HostMessage`].
///
/// Identifies host-created messages via the private [`IHostMessageInternal`] COM interface
/// (zero global locks, zero cross-plugin contention), then snapshots `id` and `attributes`
/// using `try_lock` so realtime callbacks never stall on contention.
fn try_snapshot_host_message<F>(
    message: *mut IMessage,
    target: MessageSnapshot,
    reserve_budget: F,
) -> Result<MessageSnapshot, (SnapshotRejection, MessageSnapshot)>
where
    F: FnOnce(usize) -> bool,
{
    // SAFETY: `message` comes from `IConnectionPoint::notify`; `ComRef::from_raw` checks for
    // null and `cast` queries our private IID, returning `None` for any foreign `IMessage`.
    // The returned `ComPtr` holds a COM reference for the entire snapshot call.
    let Some(msg_ref) = (unsafe { ComRef::<IMessage>::from_raw(message) }) else {
        return Err((SnapshotRejection::Unsupported, target));
    };
    let Some(internal) = msg_ref.cast::<IHostMessageInternal>() else {
        return Err((SnapshotRejection::Unsupported, target));
    };
    let data = unsafe {
        &*((((*(*internal.as_ptr()).vtbl).message_data)(internal.as_ptr())) as *const MessageData)
    };
    data.try_snapshot_into(target, reserve_budget)
}

// Host-side in-memory `IBStream`. Plugins serialize their state into a stream the host
// provides (`IComponent::getState`) and restore from one the host fills
// (`IComponent::setState`). This backs both with a growable byte buffer plus a cursor.
struct MemBuf {
    data: Vec<u8>,
    pos: usize,
}

/// Cap on how large a plugin can grow a host-provided state stream (and how far it may seek
/// into one). The cursor and the write length both come from the plugin, and the buffer grows
/// to `cursor + length`: without a bound, a wild seek turns the following write into a
/// multi-gigabyte `Vec::resize` — a capacity-overflow panic inside an `extern "system"` vtable
/// thunk, which aborts the process rather than unwinding. 64 MiB is far above any real plugin
/// state (the largest sample-library presets are a few MiB). Mirrors the `MAX_*` caps on every
/// other host-side buffer; over-cap operations fail with a result code instead of allocating.
pub const MAX_STREAM_BYTES: usize = 64 * 1024 * 1024;
const MAX_STREAM_FILENAME_UNITS: usize = 127;

/// The purpose of a host-provided stream, published under the `StateType` key of
/// `IStreamAttributes::getAttributes` so a plugin can tell a project load from a preset load.
///
/// Every variant maps to a string the SDK defines in `Steinberg::Vst::StateType`
/// (`vstpresetkeys.h`) — the `state_type_values_match_the_sdk_constants` test pins each one
/// against `vst3`'s generated constants so a typo cannot ship. `kDefault` is deliberately
/// absent: it means "restored from a preset *marked as default*, or the host wants to store a
/// default state of the plug-in", which is not something this host ever asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamStateType {
    /// `StateType::kProject` — state saved with, or restored from, a host project.
    Project,
    /// `StateType::kTrackPreset` — state saved to, or restored from, a standalone preset
    /// (a `.vstpreset` file).
    TrackPreset,
}

impl StreamStateType {
    fn attribute_value(self) -> &'static str {
        match self {
            Self::Project => "Project",
            Self::TrackPreset => "TrackPreset",
        }
    }
}

impl From<&StateContext> for StreamStateType {
    fn from(context: &StateContext) -> Self {
        match context {
            StateContext::Project => Self::Project,
            StateContext::Preset { .. } => Self::TrackPreset,
        }
    }
}

/// What the host publishes about a stream it hands a plugin: the `IStreamAttributes` entries
/// and the name `IStreamAttributes::getFileName` reports.
///
/// A struct rather than a row of `Option<&str>` parameters — the two string fields mean very
/// different things (a bare file name versus a full path) and would otherwise be trivially
/// swappable at a call site.
#[derive(Debug, Clone, Copy, Default)]
struct StreamMetadata<'a> {
    /// `PresetAttributes::kStateType`. `None` leaves the attribute off entirely, which the
    /// SDK's `Helpers::isProjectState` reports as "the host does not implement this".
    state_type: Option<StreamStateType>,
    /// What `IStreamAttributes::getFileName` returns — "filename (without file extension)".
    file_name: Option<&'a str>,
    /// `PresetAttributes::kFilePathStringType` — "full file path string (if available) where
    /// the preset comes from".
    file_path: Option<&'a str>,
}

impl<'a> StreamMetadata<'a> {
    /// Metadata that says only what kind of state the stream carries.
    fn new(state_type: StreamStateType) -> Self {
        Self {
            state_type: Some(state_type),
            file_name: None,
            file_path: None,
        }
    }

    /// The metadata a `setState` stream should carry for `context`, including the source
    /// file's path and stem when the context names one.
    fn for_state_context(context: &'a StateContext) -> Self {
        let path = context.file_path();
        Self {
            state_type: Some(StreamStateType::from(context)),
            file_name: path.and_then(|p| p.file_stem()).and_then(|s| s.to_str()),
            file_path: path.and_then(|p| p.to_str()),
        }
    }
}

/// Host implementation of `IBStream` over an in-memory buffer.
pub struct MemoryStream {
    inner: Mutex<MemBuf>,
    file_name: Option<Vec<u16>>,
    attributes: ComWrapper<HostAttributeList>,
}

impl MemoryStream {
    #[cfg(test)]
    fn new(data: Vec<u8>) -> Self {
        Self::with_metadata(data, StreamMetadata::default())
    }

    fn with_metadata(data: Vec<u8>, metadata: StreamMetadata<'_>) -> Self {
        let attributes = create_host_attribute_list();
        if let Some(state_type) = metadata.state_type {
            attributes.put(
                "StateType".to_string(),
                AttrValue::Str(state_type.attribute_value().encode_utf16().collect()),
            );
        }
        if let Some(file_path) = metadata.file_path {
            attributes.put(
                "FilePathString".to_string(),
                AttrValue::Str(file_path.encode_utf16().collect()),
            );
        }
        let file_name = metadata.file_name.map(|name| {
            name.encode_utf16()
                .take(MAX_STREAM_FILENAME_UNITS)
                .collect()
        });
        Self {
            inner: Mutex::new(MemBuf { data, pos: 0 }),
            file_name,
            attributes,
        }
    }

    /// A copy of everything written to the stream (used after `getState`).
    pub fn to_vec(&self) -> Vec<u8> {
        self.inner
            .lock()
            .map(|b| b.data.clone())
            .unwrap_or_default()
    }

    /// Take everything written to the stream without cloning, resetting the cursor to 0.
    pub fn take_vec(&self) -> Vec<u8> {
        self.inner
            .lock()
            .map(|mut b| {
                b.pos = 0;
                std::mem::take(&mut b.data)
            })
            .unwrap_or_default()
    }

    // Safe inner ops — also the unit-test surface for the read/write/seek logic.

    /// Write `src` at the cursor, zero-filling any gap a prior seek left past the end, and
    /// return the number of bytes written. `None` when the write would grow the buffer past
    /// [`MAX_STREAM_BYTES`] (or overflow `usize`), leaving the stream untouched.
    fn write_at_cursor(&self, src: &[u8]) -> Option<usize> {
        let mut b = self.inner.lock().ok()?;
        if src.is_empty() {
            return (b.pos <= MAX_STREAM_BYTES).then_some(0);
        }
        let end = b.pos.checked_add(src.len())?;
        if end > MAX_STREAM_BYTES {
            return None;
        }
        if end > b.data.len() {
            b.data.resize(end, 0);
        }
        let pos = b.pos;
        b.data[pos..end].copy_from_slice(src);
        b.pos = end;
        Some(src.len())
    }

    /// Copy up to `dst.len()` bytes starting at the cursor directly into `dst`, returning the
    /// number of bytes read. If the cursor was seeked past the end of the buffer, it is
    /// clamped to `data.len()` and `0` is returned (matching `Steinberg::MemoryStream::read`).
    fn read_into_slice(&self, dst: &mut [u8]) -> usize {
        let Ok(mut b) = self.inner.lock() else {
            return 0;
        };
        if dst.is_empty() {
            return 0;
        }
        if b.pos >= b.data.len() {
            b.pos = b.data.len();
            return 0;
        }
        let end = b.pos.saturating_add(dst.len()).min(b.data.len());
        let count = end - b.pos;
        dst[..count].copy_from_slice(&b.data[b.pos..end]);
        b.pos = end;
        count
    }

    #[cfg(test)]
    fn read_at_cursor(&self, n: usize) -> Vec<u8> {
        let mut out = vec![0u8; n];
        let count = self.read_into_slice(&mut out);
        out.truncate(count);
        out
    }

    /// Move the cursor and return its new absolute position. A position before the start is
    /// clamped to 0 (a lenient plugin seeking past the beginning still lands on a valid
    /// stream); one past [`MAX_STREAM_BYTES`] is rejected with `None`, because the cursor is
    /// what the next write grows the buffer to.
    fn seek_to(&self, pos: i64, mode: u32) -> Option<i64> {
        let mut b = self.inner.lock().ok()?;
        let base = match mode {
            SEEK_CUR => b.pos as i64,
            SEEK_END => b.data.len() as i64,
            _ => 0, // SEEK_SET
        };
        let new = base.checked_add(pos)?.max(0);
        if new > MAX_STREAM_BYTES as i64 {
            return None;
        }
        b.pos = new as usize;
        Some(new)
    }

    fn position(&self) -> i64 {
        self.inner.lock().map(|b| b.pos as i64).unwrap_or(0)
    }
}

// IBStream seek modes — fixed by the VST3 ABI. kIBSeekSet (0) is the `_` arm in seek_to.
const SEEK_CUR: u32 = 1; // kIBSeekCur
const SEEK_END: u32 = 2; // kIBSeekEnd

impl Class for MemoryStream {
    type Interfaces = (IBStream, IStreamAttributes);
}

impl IBStreamTrait for MemoryStream {
    /// Read up to `num_bytes` from the current cursor into `buffer`.
    ///
    /// # Return semantics (VST3 SDK contract)
    ///
    /// Matches Steinberg's reference streams (`Steinberg::MemoryStream::read` in
    /// `public.sdk/source/common/memorystream.cpp`, plus `BufferStream::read` and
    /// `ReadOnlyBStream::read` in `vstpresetfile.cpp`) and major VST3 hosts (JUCE, Ardour):
    /// - **Full read** (`0 < count == num_bytes`): copies `count` bytes, advances cursor,
    ///   stores `*num_bytes_read = count`, returns `kResultOk`.
    /// - **Nonzero short read** (`0 < count < num_bytes`): copies all remaining bytes,
    ///   advances cursor to EOF, stores `*num_bytes_read = count`, returns `kResultOk`.
    /// - **Zero-byte EOF** (`pos >= len`, `num_bytes > 0`): clamps cursor to `len`, leaves
    ///   `buffer` untouched, stores `*num_bytes_read = 0`, returns `kResultOk`. Standard VST3
    ///   chunk readers (`copyStream`, JUCE `readFromUnknownStream`, `IBStreamer`) terminate on
    ///   `num_bytes_read == 0`; returning `kResultFalse` at EOF would falsely fail compliant
    ///   readers that treat any non-`kResultOk` return as an I/O error on empty or
    ///   exact-chunk-multiple streams.
    /// - **Zero-length request** (`num_bytes == 0`): leaves cursor and `buffer` untouched,
    ///   stores `*num_bytes_read = 0`, returns `kResultOk`.
    /// - **Invalid arguments** (`num_bytes < 0`, or `num_bytes > 0` with null `buffer`):
    ///   stores `*num_bytes_read = 0` (when non-null), leaves cursor untouched, returns
    ///   `kResultFalse`.
    unsafe fn read(
        &self,
        buffer: *mut std::ffi::c_void,
        num_bytes: i32,
        num_bytes_read: *mut i32,
    ) -> tresult {
        if num_bytes < 0 || (num_bytes > 0 && buffer.is_null()) {
            if !num_bytes_read.is_null() {
                *num_bytes_read = 0;
            }
            return kResultFalse;
        }
        let count = if num_bytes == 0 {
            0
        } else {
            let dst = std::slice::from_raw_parts_mut(buffer as *mut u8, num_bytes as usize);
            self.read_into_slice(dst)
        };
        if !num_bytes_read.is_null() {
            *num_bytes_read = count as i32;
        }
        kResultOk
    }

    unsafe fn write(
        &self,
        buffer: *mut std::ffi::c_void,
        num_bytes: i32,
        num_bytes_written: *mut i32,
    ) -> tresult {
        if num_bytes < 0 || (num_bytes > 0 && buffer.is_null()) {
            if !num_bytes_written.is_null() {
                *num_bytes_written = 0;
            }
            return kResultFalse;
        }
        let src = if num_bytes == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(buffer as *const u8, num_bytes as usize)
        };
        // A refused write reports zero bytes written and kOutOfMemory: the plugin's own error
        // path is the only correct answer here, since panicking (or aborting on a capacity
        // overflow) would unwind out of a C++ call.
        let Some(written) = self.write_at_cursor(src) else {
            if !num_bytes_written.is_null() {
                *num_bytes_written = 0;
            }
            return kOutOfMemory;
        };
        if !num_bytes_written.is_null() {
            *num_bytes_written = written as i32;
        }
        kResultOk
    }

    unsafe fn seek(&self, pos: i64, mode: i32, result: *mut i64) -> tresult {
        let Some(new) = self.seek_to(pos, mode as u32) else {
            return kInvalidArgument;
        };
        if !result.is_null() {
            *result = new;
        }
        kResultOk
    }

    unsafe fn tell(&self, pos: *mut i64) -> tresult {
        if pos.is_null() {
            return kResultFalse;
        }
        *pos = self.position();
        kResultOk
    }
}

impl IStreamAttributesTrait for MemoryStream {
    unsafe fn getFileName(&self, name: *mut String128) -> tresult {
        if name.is_null() {
            return kInvalidArgument;
        }
        let Some(file_name) = self.file_name.as_ref() else {
            (*name).fill(0);
            return kResultFalse;
        };
        (*name).fill(0);
        let count = file_name.len().min((*name).len().saturating_sub(1));
        (&mut *name)[..count].copy_from_slice(&file_name[..count]);
        kResultOk
    }

    unsafe fn getAttributes(&self) -> *mut IAttributeList {
        self.attributes
            .as_com_ref::<IAttributeList>()
            .map(|attributes| attributes.as_ptr())
            .unwrap_or(ptr::null_mut())
    }
}

/// Create an empty attributed stream for a plugin data/state write.
pub fn create_memory_stream_with_metadata(
    file_name: Option<&str>,
    state_type: StreamStateType,
) -> ComWrapper<MemoryStream> {
    ComWrapper::new(MemoryStream::with_metadata(
        Vec::new(),
        StreamMetadata {
            file_name,
            ..StreamMetadata::new(state_type)
        },
    ))
}

/// Create an attributed stream seeded for a plugin data/state read.
pub fn create_memory_stream_from_with_metadata(
    data: Vec<u8>,
    file_name: Option<&str>,
    state_type: StreamStateType,
) -> ComWrapper<MemoryStream> {
    ComWrapper::new(MemoryStream::with_metadata(
        data,
        StreamMetadata {
            file_name,
            ..StreamMetadata::new(state_type)
        },
    ))
}

/// Create the stream a `setState` call reads from, carrying the attributes that tell the
/// plugin where the bytes came from: the `StateType`, and — when the context names a source
/// file — that file's path and stem.
pub fn create_state_restore_stream(
    data: Vec<u8>,
    context: &StateContext,
) -> ComWrapper<MemoryStream> {
    ComWrapper::new(MemoryStream::with_metadata(
        data,
        StreamMetadata::for_state_context(context),
    ))
}

// --- Linux IRunLoop ------------------------------------------------------
// VSTGUI-based editors (and most non-JUCE plugin UIs) require the host frame
// (`HostPlugFrame`) to implement `Steinberg::Linux::IRunLoop`, and some
// plugins also query `Steinberg::Linux::IRunLoop` directly from the host
// application context (`HostApplication`) during `initialize()` for
// component/controller timers and file descriptors. Both COM interfaces share
// one `RunLoopRegistry`, serviced on the host UI thread through
// `Plugin::service_run_loop()` / `ControlLink::service_run_loop()`.

/// Maximum concurrently registered Linux `IRunLoop` file-descriptor handlers.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const MAX_RUN_LOOP_HANDLERS: usize = 256;

/// Maximum concurrently registered Linux `IRunLoop` timers.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const MAX_RUN_LOOP_TIMERS: usize = 256;

/// Maximum due timers fired in a single `service_run_loop()` tick.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const MAX_RUN_LOOP_TIMERS_PER_TICK: usize = 64;

/// Maximum file-descriptor handlers notified in a single `service_run_loop()` tick.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const MAX_RUN_LOOP_HANDLERS_PER_TICK: usize = 64;

/// Classification of a file descriptor registered with Linux `IRunLoop`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) enum RunLoopFdKind {
    /// Connected to an X11 server (local `/tmp/.X11-unix/X<n>` filesystem or
    /// abstract Unix socket, a custom `DISPLAY` Unix socket path, or a TCP
    /// stream peer matching `DISPLAY`'s `6000 + display` port).
    ///
    /// XCB/Xlib clients (notably VSTGUI) read incoming wire events into an
    /// internal userspace queue during synchronous round trips, leaving no
    /// unread bytes in the kernel socket buffer while expose/repaint events
    /// are still waiting for `IEventHandler::onFDIsSet`.
    X11Connection,
    /// Any other descriptor (pipe, eventfd, timerfd, IPC socketpair, arbitrary
    /// Unix/TCP/UDP socket). Only dispatched when `poll()` reports readiness so
    /// unreadable descriptors never spin or block the UI thread.
    Other,
}

/// Target parsed from an X11 `DISPLAY` environment string.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
enum X11DisplayTarget<'a> {
    /// Local Unix socket display number (`:0`, `:99.0`, `unix/:0`).
    UnixDisplay(u16),
    /// Explicit Unix domain socket path (e.g. `/tmp/custom-x11-sock`).
    UnixPath(&'a str),
    /// TCP X11 server port (`6000 + display`, e.g. `localhost:10.0` -> `6010`).
    TcpPort(u16),
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_x11_display_target(display: &str) -> Option<X11DisplayTarget<'_>> {
    let display = display.trim();
    if display.is_empty() {
        return None;
    }
    if display.starts_with('/') {
        return Some(X11DisplayTarget::UnixPath(display));
    }
    let (host, rest) = display.rsplit_once(':')?;
    let mut parts = rest.split('.');
    let display_str = parts.next()?;
    if display_str.is_empty() || !display_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if let Some(screen_str) = parts.next() {
        if screen_str.is_empty() || !screen_str.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    if parts.next().is_some() {
        return None;
    }
    let display_num: u16 = display_str.parse().ok()?;

    if host.is_empty()
        || host.eq_ignore_ascii_case("unix")
        || host.eq_ignore_ascii_case("unix/")
        || host.eq_ignore_ascii_case("local/")
    {
        return Some(X11DisplayTarget::UnixDisplay(display_num));
    }

    let host_without_proto = host
        .strip_prefix("tcp/")
        .or_else(|| host.strip_prefix("inet/"))
        .or_else(|| host.strip_prefix("inet6/"))
        .unwrap_or(host);
    if host_without_proto.is_empty() {
        return None;
    }
    let port = 6000u16.checked_add(display_num)?;
    Some(X11DisplayTarget::TcpPort(port))
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn is_standard_x11_unix_path(path: &[u8]) -> bool {
    let Some(suffix) = path.strip_prefix(b"/tmp/.X11-unix/X") else {
        return false;
    };
    !suffix.is_empty() && suffix.iter().all(u8::is_ascii_digit)
}

/// Check whether raw `sockaddr_un::sun_path` bytes (sized to the address length
/// reported by `getpeername`) name an X11 Unix server socket — either Linux's
/// abstract namespace (`\0/tmp/.X11-unix/X<n>`), a filesystem socket
/// (`/tmp/.X11-unix/X<n>`), or an explicit Unix socket path configured in
/// `DISPLAY`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn is_x11_unix_socket_path(raw_sun_path: &[u8], display: Option<&str>) -> bool {
    if raw_sun_path.is_empty() {
        return false;
    }
    let path = if raw_sun_path[0] == 0 {
        let mut abstract_name = &raw_sun_path[1..];
        while let Some(&0) = abstract_name.last() {
            abstract_name = &abstract_name[..abstract_name.len() - 1];
        }
        abstract_name
    } else {
        let end = raw_sun_path
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(raw_sun_path.len());
        &raw_sun_path[..end]
    };
    if is_standard_x11_unix_path(path) {
        return true;
    }
    matches!(
        display.and_then(parse_x11_display_target),
        Some(X11DisplayTarget::UnixPath(custom)) if path == custom.as_bytes()
    )
}

#[cfg(target_os = "linux")]
fn socket_is_stream(fd: libc::c_int) -> bool {
    let mut sock_type: libc::c_int = 0;
    let mut opt_len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: `sock_type` and `opt_len` are valid out-pointers for `SO_TYPE`.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_TYPE,
            (&mut sock_type as *mut libc::c_int).cast(),
            &mut opt_len,
        )
    };
    rc == 0 && sock_type == libc::SOCK_STREAM
}

/// Classify a file descriptor as an X11 server connection or an ordinary
/// descriptor using `getpeername` (and `DISPLAY` for TCP / custom Unix paths).
#[cfg(target_os = "linux")]
pub(crate) fn classify_run_loop_fd(fd: vst3::Steinberg::Linux::FileDescriptor) -> RunLoopFdKind {
    let display = std::env::var("DISPLAY").ok();
    classify_run_loop_fd_with_display(fd, display.as_deref())
}

#[cfg(target_os = "linux")]
fn classify_run_loop_fd_with_display(
    fd: vst3::Steinberg::Linux::FileDescriptor,
    display: Option<&str>,
) -> RunLoopFdKind {
    if fd < 0 {
        return RunLoopFdKind::Other;
    }
    let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    // SAFETY: `storage` is large enough for any kernel socket address and `len`
    // holds its byte size. `getpeername` fails with ENOTSOCK/ENOTCONN/EBADF for
    // pipes, eventfds, timerfds, unconnected sockets, and closed descriptors.
    if unsafe {
        libc::getpeername(
            fd,
            (&mut storage as *mut libc::sockaddr_storage).cast(),
            &mut len,
        )
    } != 0
    {
        return RunLoopFdKind::Other;
    }

    match i32::from(storage.ss_family) {
        libc::AF_UNIX => {
            if !socket_is_stream(fd) {
                return RunLoopFdKind::Other;
            }
            // SAFETY: `ss_family == AF_UNIX` guarantees the kernel wrote a
            // `sockaddr_un` prefix of `len` bytes into `storage`.
            let sun_path_offset = std::mem::offset_of!(libc::sockaddr_un, sun_path);
            let max_path_len = std::mem::size_of::<libc::sockaddr_un>() - sun_path_offset;
            let path_len = (len as usize)
                .saturating_sub(sun_path_offset)
                .min(max_path_len);
            let path_bytes = unsafe {
                let base = (&storage as *const libc::sockaddr_storage).cast::<u8>();
                std::slice::from_raw_parts(base.add(sun_path_offset), path_len)
            };
            if is_x11_unix_socket_path(path_bytes, display) {
                RunLoopFdKind::X11Connection
            } else {
                RunLoopFdKind::Other
            }
        }
        libc::AF_INET => {
            if (len as usize) < std::mem::size_of::<libc::sockaddr_in>() || !socket_is_stream(fd) {
                return RunLoopFdKind::Other;
            }
            // SAFETY: `ss_family == AF_INET` and `len >= size_of::<sockaddr_in>()`.
            let sin =
                unsafe { *(&storage as *const libc::sockaddr_storage).cast::<libc::sockaddr_in>() };
            let port = u16::from_be(sin.sin_port);
            if display.and_then(parse_x11_display_target) == Some(X11DisplayTarget::TcpPort(port)) {
                RunLoopFdKind::X11Connection
            } else {
                RunLoopFdKind::Other
            }
        }
        libc::AF_INET6 => {
            if (len as usize) < std::mem::size_of::<libc::sockaddr_in6>() || !socket_is_stream(fd) {
                return RunLoopFdKind::Other;
            }
            // SAFETY: `ss_family == AF_INET6` and `len >= size_of::<sockaddr_in6>()`.
            let sin6 = unsafe {
                *(&storage as *const libc::sockaddr_storage).cast::<libc::sockaddr_in6>()
            };
            let port = u16::from_be(sin6.sin6_port);
            if display.and_then(parse_x11_display_target) == Some(X11DisplayTarget::TcpPort(port)) {
                RunLoopFdKind::X11Connection
            } else {
                RunLoopFdKind::Other
            }
        }
        _ => RunLoopFdKind::Other,
    }
}

/// Which host COM object a Linux `IRunLoop` registration came through.
///
/// Closing an editor clears only [`Self::PlugFrame`] registrations left behind
/// by a view that failed to unregister during `IPlugView::removed`, preserving
/// [`Self::HostContext`] registrations until the plugin unloads.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunLoopOwner {
    HostContext,
    PlugFrame,
}

#[cfg(target_os = "linux")]
pub(crate) struct RunLoopEventHandler {
    pub id: u64,
    pub handler: vst3::ComPtr<vst3::Steinberg::Linux::IEventHandler>,
    pub fd: vst3::Steinberg::Linux::FileDescriptor,
    pub kind: RunLoopFdKind,
    pub owner: RunLoopOwner,
}

#[cfg(target_os = "linux")]
pub(crate) struct RunLoopTimer {
    pub id: u64,
    pub handler: vst3::ComPtr<vst3::Steinberg::Linux::ITimerHandler>,
    pub interval_ms: u64,
    pub due: std::time::Instant,
    pub owner: RunLoopOwner,
}

/// Shared Linux `IRunLoop` registry backing both `HostApplication` (host
/// context) and `HostPlugFrame` (editor frame), serviced on the host UI thread
/// via `Plugin::service_run_loop()` and `ControlLink::service_run_loop()`.
#[cfg(target_os = "linux")]
pub struct RunLoopRegistry {
    pub(crate) handlers: Vec<RunLoopEventHandler>,
    pub(crate) timers: Vec<RunLoopTimer>,
    next_id: u64,
    closed: bool,
    pub(crate) timer_cursor: usize,
    pub(crate) handler_cursor: usize,
}

#[cfg(target_os = "linux")]
impl Default for RunLoopRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(target_os = "linux")]
impl RunLoopRegistry {
    pub fn new() -> Self {
        Self {
            handlers: Vec::new(),
            timers: Vec::new(),
            next_id: 1,
            closed: false,
            timer_cursor: 0,
            handler_cursor: 0,
        }
    }

    fn next_registration_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed
    }

    pub(crate) fn has_handler(&self, id: u64) -> bool {
        self.handlers.iter().any(|entry| entry.id == id)
    }

    pub(crate) fn has_timer(&self, id: u64) -> bool {
        self.timers.iter().any(|entry| entry.id == id)
    }
}

// The registry holds COM pointers into plugin code. Registrations and servicing
// run under the registry mutex and COM pointers are always released outside the
// lock before module unload; the `Send` bound is inherited from
// `PluginInternal: Send` and `HostApplication: Send + Sync` storage.
#[cfg(target_os = "linux")]
unsafe impl Send for RunLoopRegistry {}

#[cfg(target_os = "linux")]
unsafe fn register_run_loop_event_handler(
    run_loop: &Mutex<RunLoopRegistry>,
    handler: *mut vst3::Steinberg::Linux::IEventHandler,
    fd: vst3::Steinberg::Linux::FileDescriptor,
    owner: RunLoopOwner,
) -> tresult {
    let Some(handler_ref) = vst3::ComRef::from_raw(handler) else {
        return kInvalidArgument;
    };
    if fd < 0 {
        return kInvalidArgument;
    }
    // Classify outside the lock so peer-address syscalls never hold the registry mutex.
    let kind = classify_run_loop_fd(fd);
    let mut reg = run_loop.lock().unwrap_or_else(|poison| poison.into_inner());
    if reg.closed {
        return kResultFalse;
    }
    if let Some(index) = reg
        .handlers
        .iter()
        .position(|entry| entry.handler.as_ptr() == handler && entry.fd == fd)
    {
        let id = reg.next_registration_id();
        let existing = &mut reg.handlers[index];
        existing.kind = kind;
        existing.owner = owner;
        existing.id = id;
        return kResultOk;
    }
    if reg.handlers.len() >= MAX_RUN_LOOP_HANDLERS {
        return kResultFalse;
    }
    let id = reg.next_registration_id();
    reg.handlers.push(RunLoopEventHandler {
        id,
        handler: handler_ref.to_com_ptr(),
        fd,
        kind,
        owner,
    });
    kResultOk
}

#[cfg(target_os = "linux")]
unsafe fn unregister_run_loop_event_handler(
    run_loop: &Mutex<RunLoopRegistry>,
    handler: *mut vst3::Steinberg::Linux::IEventHandler,
) -> tresult {
    if handler.is_null() {
        return kInvalidArgument;
    }
    let mut removed = Vec::new();
    {
        let mut reg = run_loop.lock().unwrap_or_else(|poison| poison.into_inner());
        let mut idx = 0;
        while idx < reg.handlers.len() {
            if reg.handlers[idx].handler.as_ptr() == handler {
                removed.push(reg.handlers.remove(idx));
            } else {
                idx += 1;
            }
        }
    }
    // Release plugin COM references strictly outside the registry lock to avoid
    // deadlocks if a handler's `Release()` re-enters `IRunLoop`.
    drop(removed);
    kResultOk
}

#[cfg(target_os = "linux")]
unsafe fn register_run_loop_timer(
    run_loop: &Mutex<RunLoopRegistry>,
    handler: *mut vst3::Steinberg::Linux::ITimerHandler,
    milliseconds: vst3::Steinberg::Linux::TimerInterval,
    owner: RunLoopOwner,
) -> tresult {
    let Some(handler_ref) = vst3::ComRef::from_raw(handler) else {
        return kInvalidArgument;
    };
    let interval_ms = milliseconds.max(1);
    let due = std::time::Instant::now() + std::time::Duration::from_millis(interval_ms);
    let mut reg = run_loop.lock().unwrap_or_else(|poison| poison.into_inner());
    if reg.closed {
        return kResultFalse;
    }
    if let Some(index) = reg
        .timers
        .iter()
        .position(|entry| entry.handler.as_ptr() == handler)
    {
        let id = reg.next_registration_id();
        let existing = &mut reg.timers[index];
        existing.interval_ms = interval_ms;
        existing.due = due;
        existing.owner = owner;
        existing.id = id;
        return kResultOk;
    }
    if reg.timers.len() >= MAX_RUN_LOOP_TIMERS {
        return kResultFalse;
    }
    let id = reg.next_registration_id();
    reg.timers.push(RunLoopTimer {
        id,
        handler: handler_ref.to_com_ptr(),
        interval_ms,
        due,
        owner,
    });
    kResultOk
}

#[cfg(target_os = "linux")]
unsafe fn unregister_run_loop_timer(
    run_loop: &Mutex<RunLoopRegistry>,
    handler: *mut vst3::Steinberg::Linux::ITimerHandler,
) -> tresult {
    if handler.is_null() {
        return kInvalidArgument;
    }
    let mut removed = Vec::new();
    {
        let mut reg = run_loop.lock().unwrap_or_else(|poison| poison.into_inner());
        let mut idx = 0;
        while idx < reg.timers.len() {
            if reg.timers[idx].handler.as_ptr() == handler {
                removed.push(reg.timers.remove(idx));
            } else {
                idx += 1;
            }
        }
    }
    // Release plugin COM references outside the registry lock.
    drop(removed);
    kResultOk
}

/// Remove and release all registrations created through `owner`, keeping any
/// registrations made through the other host interface intact.
#[cfg(target_os = "linux")]
pub(crate) fn clear_run_loop_owner(run_loop: &Mutex<RunLoopRegistry>, owner: RunLoopOwner) {
    let mut removed_handlers = Vec::new();
    let mut removed_timers = Vec::new();
    {
        let mut reg = run_loop.lock().unwrap_or_else(|poison| poison.into_inner());
        let mut idx = 0;
        while idx < reg.handlers.len() {
            if reg.handlers[idx].owner == owner {
                removed_handlers.push(reg.handlers.remove(idx));
            } else {
                idx += 1;
            }
        }
        let mut idx = 0;
        while idx < reg.timers.len() {
            if reg.timers[idx].owner == owner {
                removed_timers.push(reg.timers.remove(idx));
            } else {
                idx += 1;
            }
        }
    }
    drop((removed_handlers, removed_timers));
}

/// Close the registry against future registrations and release every retained
/// plugin handler/timer COM reference outside the lock.
#[cfg(target_os = "linux")]
pub(crate) fn shutdown_run_loop(run_loop: &Mutex<RunLoopRegistry>) {
    let (removed_handlers, removed_timers) = {
        let mut reg = run_loop.lock().unwrap_or_else(|poison| poison.into_inner());
        reg.closed = true;
        (
            std::mem::take(&mut reg.handlers),
            std::mem::take(&mut reg.timers),
        )
    };
    drop((removed_handlers, removed_timers));
}

// Host implementation of `IPlugFrame` (all platforms) plus
// `Linux::IRunLoop` (Linux only). A plugin editor calls `resizeView` to ask
// the host to resize the window hosting its view (recorded; the host polls
// take_editor_resize_request), and on Linux registers its event
// handlers/timers via the IRunLoop half (serviced via
// `Plugin::service_run_loop` / `ControlLink::service_run_loop`).
pub struct HostPlugFrame {
    requested: Arc<Mutex<Option<(i32, i32)>>>,
    #[cfg(target_os = "linux")]
    run_loop: Arc<Mutex<RunLoopRegistry>>,
}

impl HostPlugFrame {
    #[cfg(target_os = "linux")]
    pub fn new(
        requested: Arc<Mutex<Option<(i32, i32)>>>,
        run_loop: Arc<Mutex<RunLoopRegistry>>,
    ) -> Self {
        Self {
            requested,
            run_loop,
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub fn new(requested: Arc<Mutex<Option<(i32, i32)>>>) -> Self {
        Self { requested }
    }
}

#[cfg(target_os = "linux")]
impl Class for HostPlugFrame {
    type Interfaces = (IPlugFrame, vst3::Steinberg::Linux::IRunLoop);
}

#[cfg(not(target_os = "linux"))]
impl Class for HostPlugFrame {
    type Interfaces = (IPlugFrame,);
}

#[cfg(target_os = "linux")]
impl vst3::Steinberg::Linux::IRunLoopTrait for HostPlugFrame {
    unsafe fn registerEventHandler(
        &self,
        handler: *mut vst3::Steinberg::Linux::IEventHandler,
        fd: vst3::Steinberg::Linux::FileDescriptor,
    ) -> tresult {
        register_run_loop_event_handler(&self.run_loop, handler, fd, RunLoopOwner::PlugFrame)
    }

    unsafe fn unregisterEventHandler(
        &self,
        handler: *mut vst3::Steinberg::Linux::IEventHandler,
    ) -> tresult {
        unregister_run_loop_event_handler(&self.run_loop, handler)
    }

    unsafe fn registerTimer(
        &self,
        handler: *mut vst3::Steinberg::Linux::ITimerHandler,
        milliseconds: vst3::Steinberg::Linux::TimerInterval,
    ) -> tresult {
        register_run_loop_timer(
            &self.run_loop,
            handler,
            milliseconds,
            RunLoopOwner::PlugFrame,
        )
    }

    unsafe fn unregisterTimer(
        &self,
        handler: *mut vst3::Steinberg::Linux::ITimerHandler,
    ) -> tresult {
        unregister_run_loop_timer(&self.run_loop, handler)
    }
}

impl IPlugFrameTrait for HostPlugFrame {
    unsafe fn resizeView(&self, view: *mut IPlugView, new_size: *mut ViewRect) -> tresult {
        let Some(view) = ComRef::<IPlugView>::from_raw(view) else {
            return kInvalidArgument;
        };
        if new_size.is_null() {
            return kInvalidArgument;
        }
        let r = &*new_size;
        let Some(width) = r.right.checked_sub(r.left).filter(|width| *width > 0) else {
            return kInvalidArgument;
        };
        let Some(height) = r.bottom.checked_sub(r.top).filter(|height| *height > 0) else {
            return kInvalidArgument;
        };

        match self.requested.lock() {
            Ok(mut slot) => *slot = Some((width, height)),
            Err(_) => return kInternalError,
        }
        // Drop the slot lock before invoking plugin code. `onSize` is required in this exact
        // callstack and may re-enter `resizeView`; retaining the mutex here would deadlock and
        // overwriting the slot after the callback would lose the nested request.
        view.onSize(new_size)
    }
}

/// Create a host plug-frame backed by a shared resize-request slot (and, on
/// Linux, a run-loop registry - see `RunLoopRegistry`).
#[cfg(target_os = "linux")]
pub fn create_host_plug_frame(
    requested: Arc<Mutex<Option<(i32, i32)>>>,
    run_loop: Arc<Mutex<RunLoopRegistry>>,
) -> ComWrapper<HostPlugFrame> {
    ComWrapper::new(HostPlugFrame::new(requested, run_loop))
}

/// Create a host plug-frame backed by a shared resize-request slot.
#[cfg(not(target_os = "linux"))]
pub fn create_host_plug_frame(
    requested: Arc<Mutex<Option<(i32, i32)>>>,
) -> ComWrapper<HostPlugFrame> {
    ComWrapper::new(HostPlugFrame::new(requested))
}

/// Cap on buffered editor feedback — the parameter changes and gesture events a plugin's editor
/// reports through `IComponentHandler`. Both are drained only by an optional host poll
/// (`Plugin::get_parameter_changes` / `Plugin::take_parameter_edits`), so a host that never polls
/// would otherwise grow them for the plugin's whole lifetime: dragging a knob emits one
/// `performEdit` per UI frame. Mirrors `MAX_OUTPUT_MIDI` on the outgoing side — pre-reserved so
/// steady-state pushes never reallocate, and pushes past the cap are dropped.
pub const MAX_EDITOR_FEEDBACK: usize = 4096;

/// Cap on the queued host-notification stream — the `IComponentHandler2` / `IUnitHandler` /
/// `IProgress` requests a plugin raises, drained by `Plugin::take_host_notifications`.
///
/// Unlike the editor-feedback caps, reaching this one is reported to the plugin: the handler
/// returns `kResultFalse` from `setDirty` / `requestOpenEditor` / `startGroupEdit` /
/// `finishGroupEdit` / `notifyUnitSelection` / `notifyProgramListChange` /
/// `notifyUnitByBusChange` / `IProgress::start` rather than silently discarding the request,
/// so a plugin that checks its result code learns the host refused it. Hosts must therefore
/// drain `take_host_notifications` regularly (once per UI frame is plenty) or the queue fills
/// and the plugin starts seeing refusals.
pub const MAX_HOST_NOTIFICATIONS: usize = 1024;
const MAX_CONTEXT_MENU_ITEMS: usize = 256;

struct PendingContextMenuItem {
    tag: i32,
    flags: i32,
    target: Option<ComPtr<IContextMenuTarget>>,
}

struct ContextMenuRegistry {
    next_menu_id: AtomicU64,
    pending: Mutex<HashMap<u64, Vec<PendingContextMenuItem>>>,
    owner_thread: ThreadId,
}

impl ContextMenuRegistry {
    fn new() -> Self {
        Self {
            next_menu_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::with_capacity(MAX_HOST_NOTIFICATIONS)),
            owner_thread: thread::current().id(),
        }
    }

    fn clear(&self) {
        // Drain under the lock and drop `ComPtr<IContextMenuTarget>` outside it so plugin
        // COM `Release()` cannot re-enter this mutex.
        let drained: Vec<Vec<PendingContextMenuItem>> = {
            let mut menus = self
                .pending
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            menus.drain().map(|(_, items)| items).collect()
        };
        drop(drained);
    }

    fn execute(&self, menu_id: u64, item_id: u32) -> crate::Result<()> {
        if thread::current().id() != self.owner_thread {
            return Err(crate::Error::Other(
                "context-menu targets must be invoked on the plugin control thread".to_string(),
            ));
        }
        let (tag, target) = {
            let mut menus = self
                .pending
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let items = menus.get(&menu_id).ok_or_else(|| {
                crate::Error::Other("context menu is no longer pending".to_string())
            })?;
            let item = items.get(item_id as usize).ok_or_else(|| {
                crate::Error::Other("context-menu item id is out of range".to_string())
            })?;
            if item.flags & IContextMenuItem_::Flags_::kIsDisabled as i32 != 0
                || item.flags & IContextMenuItem_::Flags_::kIsSeparator as i32 != 0
            {
                return Err(crate::Error::Other(
                    "context-menu item is not executable".to_string(),
                ));
            }
            if item.target.is_none() {
                return Err(crate::Error::Other(
                    "context-menu item has no executable target".to_string(),
                ));
            }
            let tag = item.tag;
            let target = item.target.clone();
            menus.remove(&menu_id);
            (tag, target)
        };
        let result = unsafe {
            target
                .as_ref()
                .ok_or_else(|| crate::Error::Other("context-menu target disappeared".to_string()))?
                .executeMenuItem(tag)
        };
        if result == kResultOk || result == kResultTrue {
            Ok(())
        } else {
            Err(crate::Error::Other(format!(
                "plugin rejected context-menu command: {result:#x}"
            )))
        }
    }

    fn dismiss(&self, menu_id: u64) -> crate::Result<()> {
        if thread::current().id() != self.owner_thread {
            return Err(crate::Error::Other(
                "context menus must be dismissed on the plugin control thread".to_string(),
            ));
        }
        if self
            .pending
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&menu_id)
            .is_some()
        {
            Ok(())
        } else {
            Err(crate::Error::Other(
                "context menu is no longer pending".to_string(),
            ))
        }
    }
}

struct StoredContextMenuItem {
    item: IContextMenuItem,
    target: Option<ComPtr<IContextMenuTarget>>,
}

struct HostContextMenu {
    parameter_id: Option<u32>,
    items: Mutex<Vec<StoredContextMenuItem>>,
    notifications: Arc<Mutex<Vec<crate::plugin::HostNotification>>>,
    registry: Arc<ContextMenuRegistry>,
}

impl Class for HostContextMenu {
    type Interfaces = (IContextMenu,);
}

impl IContextMenuTrait for HostContextMenu {
    unsafe fn getItemCount(&self) -> i32 {
        self.items
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .len()
            .min(i32::MAX as usize) as i32
    }

    unsafe fn getItem(
        &self,
        index: i32,
        item: *mut IContextMenuItem,
        target: *mut *mut IContextMenuTarget,
    ) -> tresult {
        if index < 0 || item.is_null() || target.is_null() {
            return kInvalidArgument;
        }
        *target = ptr::null_mut();
        let items = self
            .items
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(stored) = items.get(index as usize) else {
            return kInvalidArgument;
        };
        *item = stored.item;
        if let Some(stored_target) = stored.target.as_ref() {
            let owned_target = stored_target.clone();
            *target = owned_target.as_ptr();
            std::mem::forget(owned_target);
        }
        kResultOk
    }

    unsafe fn addItem(
        &self,
        item: *const IContextMenuItem,
        target: *mut IContextMenuTarget,
    ) -> tresult {
        if item.is_null() {
            return kInvalidArgument;
        }
        let target =
            ComRef::<IContextMenuTarget>::from_raw(target).map(|target| target.to_com_ptr());
        let mut items = self
            .items
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if items.len() >= MAX_CONTEXT_MENU_ITEMS {
            return kResultFalse;
        }
        items.push(StoredContextMenuItem {
            item: *item,
            target,
        });
        kResultOk
    }

    unsafe fn removeItem(
        &self,
        item: *const IContextMenuItem,
        target: *mut IContextMenuTarget,
    ) -> tresult {
        if item.is_null() {
            return kInvalidArgument;
        }
        let requested = &*item;
        let mut items = self
            .items
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(index) = items.iter().position(|stored| {
            stored.item.name == requested.name
                && stored.item.tag == requested.tag
                && stored.item.flags == requested.flags
                && stored
                    .target
                    .as_ref()
                    .map_or(ptr::null_mut(), ComPtr::as_ptr)
                    == target
        }) else {
            return kResultFalse;
        };
        items.remove(index);
        kResultOk
    }

    unsafe fn popup(&self, x: i32, y: i32) -> tresult {
        let items = self
            .items
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let public_items = items
            .iter()
            .enumerate()
            .map(|(index, stored)| crate::plugin::ContextMenuItem {
                item_id: index as u32,
                name: crate::internal::utils::vst_string_to_string(&stored.item.name),
                tag: stored.item.tag,
                flags: stored.item.flags,
            })
            .collect::<Vec<_>>();
        let pending_items = items
            .iter()
            .map(|stored| PendingContextMenuItem {
                tag: stored.item.tag,
                flags: stored.item.flags,
                target: stored.target.clone(),
            })
            .collect::<Vec<_>>();
        drop(items);

        let mut notifications = self
            .notifications
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if notifications.len() >= MAX_HOST_NOTIFICATIONS {
            return kResultFalse;
        }
        let mut pending = self
            .registry
            .pending
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if pending.len() >= MAX_HOST_NOTIFICATIONS {
            return kResultFalse;
        }
        let menu_id = self.registry.next_menu_id.fetch_add(1, Ordering::Relaxed);
        pending.insert(menu_id, pending_items);
        notifications.push(crate::plugin::HostNotification::ContextMenuRequested {
            menu_id,
            parameter_id: self.parameter_id,
            x,
            y,
            items: public_items,
        });
        kResultOk
    }
}

// Component Handler implementation
//
// # Two independently ordered streams
//
// Everything a plugin reports through the component handler lands in one of two queues, and
// **the two are ordered only within themselves — there is no cross-ordering between them**:
//
// - `edits` — the per-parameter gesture log (`beginEdit`/`performEdit`/`endEdit`), drained by
//   `take_parameter_edits`.
// - `notifications` — the control-plane request log (`IComponentHandler2`, `IUnitHandler`,
//   `IComponentHandler3` context menus, `IProgress`), drained by `take_host_notifications`.
//
// `startGroupEdit` / `finishGroupEdit` therefore arrive as `HostNotification::GroupEditStarted`
// / `GroupEditFinished` in the *notification* stream while the parameter edits they are meant
// to bracket arrive in the *edit* stream. Nothing records where the bracket fell relative to a
// specific `ParameterEdit`, so a host cannot currently tell which edits belonged to a group —
// only that a group was opened and closed at some point between two drains. Treat the brackets
// as an "a multi-parameter change is in flight" hint (e.g. coalesce undo), not as a delimiter.
// Interleaving them into one ordered stream would change the public shape of both accessors
// and is not implemented.
pub struct ComponentHandler {
    progress: Mutex<ProgressState>,
    // Track parameter changes from the plugin
    pub parameter_changes: Arc<Mutex<Vec<(u32, f64)>>>,
    // Ordered log of begin/change/end gestures the editor reports, preserving their order so
    // the host can reconstruct each gesture (drained via `take_parameter_edits`). This is the
    // richer superset of `parameter_changes` (which keeps only the value changes for the DSP).
    // Ordered against itself only — see the type comment about the group-edit brackets.
    edits: Arc<Mutex<Vec<crate::plugin::ParameterEdit>>>,
    // Gestures refused at `MAX_EDITOR_FEEDBACK`, here or by the audio thread's capture of the
    // log (`Plugin::capture_parameter_edits`), counted so a host can say some were lost.
    edit_refusals: AtomicU64,
    // Raised by every `setDirty(true)`, refused or not, and shared with the control link
    // (`Plugin::control_link`), which takes it without the queue below or the `Plugin`.
    dirty_raised: Arc<AtomicBool>,
    // Union of every `restartComponent` flag the plugin has raised since the host last drained
    // it. A bitmask rather than a log: the flags are idempotent requests ("my latency changed",
    // "re-read my parameters"), so accumulating them is both complete and inherently bounded —
    // a plugin that spams restartComponent while nothing polls costs one word, not a queue.
    // Shared with the control link (`Plugin::control_link`), which takes it without the `Plugin`.
    restart_flags: Arc<AtomicI32>,
    // Ordered IComponentHandler2 / IUnitHandler / IProgress / context-menu requests. These are
    // control-plane work items, never executed from inside the plugin callback. Ordered against
    // themselves only — not against `edits`. Capped at MAX_HOST_NOTIFICATIONS, and a push past
    // the cap is *refused* (kResultFalse to the plugin) rather than dropped, so a host that
    // never drains makes the plugin's own requests start failing.
    notifications: Arc<Mutex<Vec<crate::plugin::HostNotification>>>,
    context_menus: Arc<ContextMenuRegistry>,
    param_mirror: Option<Arc<crate::internal::plugin_impl::ParameterMirror>>,
}

impl ComponentHandler {
    pub fn new(parameter_changes: Arc<Mutex<Vec<(u32, f64)>>>) -> Self {
        ComponentHandler {
            progress: Mutex::new(ProgressState::default()),
            parameter_changes,
            edits: Arc::new(Mutex::new(Vec::with_capacity(MAX_EDITOR_FEEDBACK))),
            edit_refusals: AtomicU64::new(0),
            dirty_raised: Arc::new(AtomicBool::new(false)),
            restart_flags: Arc::new(AtomicI32::new(0)),
            notifications: Arc::new(Mutex::new(Vec::with_capacity(MAX_HOST_NOTIFICATIONS))),
            context_menus: Arc::new(ContextMenuRegistry::new()),
            param_mirror: None,
        }
    }

    /// Release any pending `IContextMenuTarget` COM references before component/controller
    /// termination so plugin targets are never released after `terminate()`.
    pub fn clear_context_menus(&self) {
        self.context_menus.clear();
    }

    /// Attach the plugin's bounded latest-value parameter mirror so editor drags coalesce
    /// independently of bounded gesture/change buffers.
    pub(crate) fn with_parameter_mirror(
        mut self,
        mirror: Arc<crate::internal::plugin_impl::ParameterMirror>,
    ) -> Self {
        self.param_mirror = Some(mirror);
        self
    }

    /// Take the accumulated `restartComponent` flags, clearing them. The `Plugin` and its control
    /// link take them through [`Self::restart_word`].
    #[cfg(test)]
    pub fn take_restart_flags(&self) -> crate::plugin::RestartFlags {
        crate::plugin::RestartFlags::from_bits(self.restart_flags.swap(0, Ordering::AcqRel))
    }

    /// Drain the ordered parameter-edit gesture log accumulated since the last call.
    ///
    /// Ordered relative to other parameter edits only. The `startGroupEdit`/`finishGroupEdit`
    /// brackets live in the separate `take_host_notifications` stream with no recorded
    /// interleaving, so the edits that a group covered cannot be identified — see the type
    /// comment on [`ComponentHandler`].
    ///
    /// Capped at [`MAX_EDITOR_FEEDBACK`]; gestures past the cap are dropped (the plugin is not
    /// told, because `IComponentHandler` has no result code a plugin acts on here).
    pub fn take_parameter_edits(&self) -> Vec<crate::plugin::ParameterEdit> {
        // A COM FFI callback could be mid-push when a previous one panicked; recover the lock
        // rather than propagating a poison panic across the boundary.
        let mut edits = self.edits.lock().unwrap_or_else(|p| p.into_inner());
        // Drain in place rather than `mem::take`: taking the `Vec` would leave a zero-capacity
        // buffer behind, so the next editor gesture would reallocate on the COM callback path.
        edits.drain(..).collect()
    }

    /// Drain ordered host requests raised through `IComponentHandler2`, `IUnitHandler`,
    /// `IComponentHandler3` and `IProgress`.
    ///
    /// Ordered relative to other notifications only — never against
    /// [`Self::take_parameter_edits`]. In particular `GroupEditStarted`/`GroupEditFinished`
    /// cannot be correlated with the parameter edits they bracket; see the type comment on
    /// [`ComponentHandler`].
    ///
    /// **Drain this regularly.** The queue is capped at [`MAX_HOST_NOTIFICATIONS`] and a push
    /// past the cap returns `kResultFalse` to the plugin, so a host that never drains starts
    /// making the plugin's own `setDirty` / `requestOpenEditor` / group-edit /
    /// progress-reporting calls fail.
    // The plugin drains through the control link's copy of the queue; tests drain here.
    #[cfg(test)]
    pub fn take_host_notifications(&self) -> Vec<crate::plugin::HostNotification> {
        let mut notifications = self
            .notifications
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        notifications.split_off(0)
    }

    pub fn execute_context_menu_item(&self, menu_id: u64, item_id: u32) -> crate::Result<()> {
        self.context_menus.execute(menu_id, item_id)
    }

    pub fn dismiss_context_menu(&self, menu_id: u64) -> crate::Result<()> {
        self.context_menus.dismiss(menu_id)
    }

    // Append a gesture event, recovering a poisoned lock (these run on the COM FFI callback
    // path, where a panic would unwind across the C++ boundary — UB).
    fn push_edit(&self, edit: crate::plugin::ParameterEdit) {
        let mut edits = self.edits.lock().unwrap_or_else(|p| p.into_inner());
        if edits.len() < MAX_EDITOR_FEEDBACK {
            edits.push(edit);
        } else {
            self.count_edit_refusal();
        }
    }

    /// The gesture log itself, for the audio thread's capture, which only `try_lock`s it.
    pub(crate) fn edit_log(&self) -> &Mutex<Vec<crate::plugin::ParameterEdit>> {
        &self.edits
    }

    /// Count one gesture lost: refused at the log's cap, or past the capture's buffer.
    pub(crate) fn count_edit_refusal(&self) {
        self.edit_refusals.fetch_add(1, Ordering::Relaxed);
    }

    /// Gestures lost since the plugin loaded; see [`Self::count_edit_refusal`].
    pub(crate) fn edit_refusals(&self) -> u64 {
        self.edit_refusals.load(Ordering::Relaxed)
    }

    /// The flag every `setDirty(true)` raises, shared.
    pub(crate) fn dirty_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.dirty_raised)
    }

    /// The word `restartComponent` raises its flags in, shared.
    pub(crate) fn restart_word(&self) -> Arc<AtomicI32> {
        Arc::clone(&self.restart_flags)
    }

    /// The request queue, shared with the control link, which drains it for the `Plugin`.
    pub(crate) fn notification_queue(&self) -> Arc<Mutex<Vec<crate::plugin::HostNotification>>> {
        Arc::clone(&self.notifications)
    }

    fn push_notification(&self, notification: crate::plugin::HostNotification) -> bool {
        let mut notifications = self
            .notifications
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if notifications.len() >= MAX_HOST_NOTIFICATIONS {
            return false;
        }
        notifications.push(notification);
        true
    }
}

impl Class for ComponentHandler {
    type Interfaces = (
        IComponentHandler,
        IComponentHandler2,
        IComponentHandler3,
        IProgress,
        IComponentHandlerBusActivation,
        IUnitHandler,
        IUnitHandler2,
    );
}

impl IComponentHandlerTrait for ComponentHandler {
    unsafe fn beginEdit(&self, id: u32) -> i32 {
        log::debug!("Host: Begin edit for parameter {}", id);
        self.push_edit(crate::plugin::ParameterEdit {
            id,
            kind: crate::plugin::ParameterEditKind::BeginGesture,
            value: None,
        });
        kResultOk
    }

    unsafe fn performEdit(&self, id: u32, value_normalized: f64) -> i32 {
        log::debug!(
            "Host: Perform edit for parameter {} = {}",
            id,
            value_normalized
        );
        // Store the parameter change for the DSP-feeding drain...
        if value_normalized.is_finite() {
            if let Some(ref mirror) = self.param_mirror {
                mirror.record_editor_edit(id, value_normalized);
            }
        }
        if let Ok(mut changes) = self.parameter_changes.lock() {
            if changes.len() < MAX_EDITOR_FEEDBACK {
                changes.push((id, value_normalized));
            }
        }
        // ...and as an ordered gesture event for the richer `take_parameter_edits` drain.
        self.push_edit(crate::plugin::ParameterEdit {
            id,
            kind: crate::plugin::ParameterEditKind::ValueChange,
            value: Some(value_normalized),
        });
        kResultOk
    }

    unsafe fn endEdit(&self, id: u32) -> i32 {
        log::debug!("Host: End edit for parameter {}", id);
        self.push_edit(crate::plugin::ParameterEdit {
            id,
            kind: crate::plugin::ParameterEditKind::EndGesture,
            value: None,
        });
        kResultOk
    }

    unsafe fn restartComponent(&self, flags: i32) -> i32 {
        log::debug!("Host: Restart component requested with flags: {flags:#x}");
        // Recorded for the host to poll (`Plugin::take_restart_flags`), not acted on here: the
        // host decides what a restart means for it. See `RestartFlags` for which flags this
        // library handles on the host's behalf (none, currently) and which need host action.
        self.restart_flags.fetch_or(flags, Ordering::AcqRel);
        kResultOk
    }
}

impl IComponentHandlerBusActivationTrait for ComponentHandler {
    unsafe fn requestBusActivation(
        &self,
        media: i32,
        direction: i32,
        index: i32,
        state: u8,
    ) -> tresult {
        let media_type = match media {
            0 => crate::audio::MediaType::Audio,
            1 => crate::audio::MediaType::Event,
            _ => return kInvalidArgument,
        };
        let direction = match direction {
            0 => crate::audio::BusDirection::Input,
            1 => crate::audio::BusDirection::Output,
            _ => return kInvalidArgument,
        };
        if index < 0 {
            return kInvalidArgument;
        }
        if self.push_notification(crate::plugin::HostNotification::BusActivationRequested {
            media_type,
            direction,
            bus_index: index,
            active: state != 0,
        }) {
            kResultOk
        } else {
            kResultFalse
        }
    }
}

impl IComponentHandler3Trait for ComponentHandler {
    unsafe fn createContextMenu(
        &self,
        plug_view: *mut IPlugView,
        parameter_id: *const u32,
    ) -> *mut IContextMenu {
        if plug_view.is_null() {
            return ptr::null_mut();
        }
        let menu = ComWrapper::new(HostContextMenu {
            parameter_id: parameter_id.as_ref().copied(),
            items: Mutex::new(Vec::with_capacity(16)),
            notifications: self.notifications.clone(),
            registry: self.context_menus.clone(),
        });
        let Some(menu) = menu.to_com_ptr::<IContextMenu>() else {
            return ptr::null_mut();
        };
        let raw = menu.as_ptr();
        std::mem::forget(menu);
        raw
    }
}

impl IComponentHandler2Trait for ComponentHandler {
    unsafe fn setDirty(&self, state: u8) -> i32 {
        log::debug!("Host: Plugin marked state as dirty (state: {})", state);
        if state != 0 {
            self.dirty_raised.store(true, Ordering::Release);
        }
        if self.push_notification(crate::plugin::HostNotification::DirtyChanged(state != 0)) {
            kResultOk
        } else {
            kResultFalse
        }
    }

    unsafe fn requestOpenEditor(&self, name: *const std::os::raw::c_char) -> i32 {
        log::debug!("Host: Plugin requested editor open");
        let name = if name.is_null() {
            None
        } else {
            Some(CStr::from_ptr(name).to_string_lossy().into_owned())
        };
        if self.push_notification(crate::plugin::HostNotification::OpenEditorRequested { name }) {
            kResultOk
        } else {
            kResultFalse
        }
    }

    // The group brackets land in the notification stream while the edits they bracket land in
    // the gesture stream; nothing records the interleaving. See the `ComponentHandler` type
    // comment for what a host can and cannot conclude from them.
    unsafe fn startGroupEdit(&self) -> i32 {
        log::debug!("Host: Plugin started group edit");
        if self.push_notification(crate::plugin::HostNotification::GroupEditStarted) {
            kResultOk
        } else {
            kResultFalse
        }
    }

    unsafe fn finishGroupEdit(&self) -> i32 {
        log::debug!("Host: Plugin finished group edit");
        if self.push_notification(crate::plugin::HostNotification::GroupEditFinished) {
            kResultOk
        } else {
            kResultFalse
        }
    }
}

impl IUnitHandlerTrait for ComponentHandler {
    unsafe fn notifyUnitSelection(&self, unit_id: i32) -> tresult {
        if self.push_notification(crate::plugin::HostNotification::UnitSelectionChanged { unit_id })
        {
            kResultOk
        } else {
            kResultFalse
        }
    }

    unsafe fn notifyProgramListChange(&self, list_id: i32, program_index: i32) -> tresult {
        if self.push_notification(crate::plugin::HostNotification::ProgramListChanged {
            list_id,
            program_index: (program_index >= 0).then_some(program_index),
        }) {
            kResultOk
        } else {
            kResultFalse
        }
    }
}

impl IUnitHandler2Trait for ComponentHandler {
    unsafe fn notifyUnitByBusChange(&self) -> tresult {
        if self.push_notification(crate::plugin::HostNotification::UnitByBusChanged) {
            kResultOk
        } else {
            kResultFalse
        }
    }
}

// Event List implementation
/// Cap on queued events. The input list's only drain is `process()`, which returns early while
/// the plugin isn't processing, so a host that sends MIDI to a stopped plugin would otherwise
/// grow this forever (and then dump every stale event into the first block once it starts). Far
/// above any single block's working set; same pre-reserve/drop-when-full policy as
/// `MAX_OUTPUT_MIDI`.
pub const MAX_QUEUED_EVENTS: usize = 4096;
const MAX_QUEUED_EVENT_PAYLOAD_BYTES: usize = 8 * 1024 * 1024;

pub struct HostEventList {
    pub events: Mutex<Vec<PluginEvent>>,
    count: AtomicUsize,
    payload_bytes: AtomicUsize,
    /// Data-event buffers reserved off the audio thread ([`Self::reserve_payloads`]). A
    /// queued data event's bytes come back here when the event leaves the list, instead of
    /// being freed, so a host can carry SysEx through `process` with no allocation or free.
    spare_payloads: Mutex<PayloadReserve>,
}

/// The data-event buffers a host reserved, and how to recognise them when they come back.
///
/// A [`PluginEvent`] carries no mark of where its bytes came from, so a reserved buffer is
/// told apart from one `send_sysex` allocated by its heap address. Only reserved buffers
/// take a slot in `spare`: every slot is owed to a reserved buffer that is out on a queued
/// event, and an ordinary buffer that took one would have that reserved buffer freed on the
/// audio thread when it returned.
#[derive(Default)]
struct PayloadReserve {
    /// Reserved buffers not riding a queued event. Its capacity is held at the number of
    /// buffers ever reserved, so a returning buffer always has a slot and the push never
    /// allocates.
    spare: Vec<Vec<u8>>,
    /// Heap address of every reserved buffer, sorted. A reserved buffer is only ever filled
    /// within its capacity, so its address never changes.
    addresses: Vec<usize>,
}

impl PayloadReserve {
    fn is_reserved(&self, buffer: &[u8]) -> bool {
        self.addresses
            .binary_search(&(buffer.as_ptr() as usize))
            .is_ok()
    }
}

impl HostEventList {
    pub fn new() -> Self {
        Self {
            events: Mutex::new(Vec::with_capacity(MAX_QUEUED_EVENTS)),
            count: AtomicUsize::new(0),
            payload_bytes: AtomicUsize::new(0),
            spare_payloads: Mutex::new(PayloadReserve::default()),
        }
    }

    /// Reserve `count` data-event buffers of `bytes` capacity each, adding to those already
    /// reserved. It allocates, so call it before processing starts.
    pub fn reserve_payloads(&self, count: usize, bytes: usize) {
        let Ok(mut reserve) = self.spare_payloads.lock() else {
            return;
        };
        let PayloadReserve { spare, addresses } = &mut *reserve;
        // Each buffer needs an allocation of its own for its address to identify it; a
        // zero-capacity `Vec` shares a dangling pointer with every other.
        let bytes = bytes.max(1);
        // Sized against every buffer ever reserved, not just those free right now, so a
        // buffer out on a queued event keeps a slot to come back to.
        let total = addresses.len().saturating_add(count);
        spare.reserve_exact(total.saturating_sub(spare.len()));
        addresses.reserve_exact(count);
        for _ in 0..count {
            let buffer = Vec::with_capacity(bytes);
            let address = buffer.as_ptr() as usize;
            let slot = addresses.partition_point(|&known| known < address);
            addresses.insert(slot, address);
            spare.push(buffer);
        }
    }

    /// Queue a data event carrying a copy of `bytes` in a reserved buffer, the smallest one
    /// that fits. Allocates and frees nothing: with no reserved buffer free that fits, or the
    /// list full, the event is not queued and `false` is returned.
    pub fn add_data_from_slice(
        &self,
        bus_index: i32,
        sample_offset: i32,
        data_type: u32,
        bytes: &[u8],
    ) -> bool {
        let Ok(mut reserve) = self.spare_payloads.lock() else {
            return false;
        };
        // Smallest fit, so a short message never takes the buffer a long one needs.
        let Some(index) = reserve
            .spare
            .iter()
            .enumerate()
            .filter(|(_, buffer)| buffer.capacity() >= bytes.len())
            .min_by_key(|(_, buffer)| buffer.capacity())
            .map(|(index, _)| index)
        else {
            return false;
        };
        let mut buffer = reserve.spare.swap_remove(index);
        drop(reserve);
        buffer.clear();
        buffer.extend_from_slice(bytes);
        self.add_event(PluginEvent {
            bus_index,
            sample_offset,
            ppq_position: 0.0,
            flags: 0,
            data: PluginEventData::Data {
                data_type,
                bytes: buffer,
            },
        })
    }

    /// Give a reserved data-event buffer back to the reserve, and drop anything else the event
    /// owns. A buffer the reserve never held, such as one from `send_sysex`, is freed here as
    /// it was before the reserve existed; it never takes the slot a reserved buffer is owed.
    pub fn recycle(&self, event: PluginEvent) {
        let PluginEventData::Data { bytes, .. } = event.data else {
            return;
        };
        let Ok(mut reserve) = self.spare_payloads.lock() else {
            return;
        };
        // A reserved buffer always has a slot; the capacity check only keeps this push from
        // ever allocating on the audio thread.
        if reserve.is_reserved(&bytes) && reserve.spare.len() < reserve.spare.capacity() {
            reserve.spare.push(bytes);
        }
    }

    pub fn clear(&self) {
        if self.count.load(Ordering::Acquire) == 0 {
            return;
        }
        match self.events.lock() {
            Ok(mut events) => {
                for event in events.drain(..) {
                    self.recycle(event);
                }
                self.count.store(0, Ordering::Release);
                self.payload_bytes.store(0, Ordering::Relaxed);
                log::trace!("HostEventList: Cleared all events");
            }
            Err(_) => {
                log::error!("HostEventList: Failed to lock events for clear");
            }
        }
    }

    /// Move queued events into reusable optional slots for allocation-free chunk routing.
    pub fn take_into_slots(&self, out: &mut Vec<Option<PluginEvent>>) {
        out.clear();
        if self.count.load(Ordering::Acquire) == 0 {
            return;
        }
        if let Ok(mut events) = self.events.lock() {
            out.extend(events.drain(..).map(Some));
            self.count.store(0, Ordering::Release);
            self.payload_bytes.store(0, Ordering::Relaxed);
        }
    }

    /// Clamp every queued event's sample offset in place to `0..max_offset` (or `0` when
    /// `frames == 0`), avoiding the `chunk_events` round-trip on the common single-chunk path.
    pub fn clamp_offsets_in_place(&self, frames: usize) {
        if self.count.load(Ordering::Acquire) == 0 {
            return;
        }
        let max_offset = if frames == 0 {
            0
        } else {
            i32::try_from(frames - 1).unwrap_or(i32::MAX)
        };
        if let Ok(mut events) = self.events.lock() {
            for event in events.iter_mut() {
                event.sample_offset = event.sample_offset.clamp(0, max_offset);
            }
        }
    }

    /// Replace the queued events with `events`, reusing the existing allocation. Capped like
    /// every other path into the list; the excess is dropped with a warning.
    pub fn reset_with(&self, events: impl IntoIterator<Item = PluginEvent>) {
        let Ok(mut queued) = self.events.lock() else {
            log::error!("HostEventList: Failed to lock events for reset_with");
            return;
        };
        for event in queued.drain(..) {
            self.recycle(event);
        }
        let mut payload_bytes = 0usize;
        for event in events {
            if queued.len() >= MAX_QUEUED_EVENTS {
                log::warn!("HostEventList: dropping event, queue full at {MAX_QUEUED_EVENTS}");
                self.recycle(event);
                continue;
            }
            let next_payload_bytes = payload_bytes.saturating_add(event.payload_bytes());
            if next_payload_bytes > MAX_QUEUED_EVENT_PAYLOAD_BYTES {
                log::warn!(
                    "HostEventList: dropping event, payload budget exceeds \
                     {MAX_QUEUED_EVENT_PAYLOAD_BYTES} bytes"
                );
                self.recycle(event);
                continue;
            }
            payload_bytes = next_payload_bytes;
            queued.push(event);
        }
        self.count.store(queued.len(), Ordering::Release);
        self.payload_bytes.store(payload_bytes, Ordering::Relaxed);
    }

    /// True if the list currently holds no events.
    pub fn is_empty(&self) -> bool {
        self.count.load(Ordering::Acquire) == 0
    }

    /// Move each queued event into `f`, leaving the list empty while retaining its backing
    /// allocation. Pointer-backed payloads therefore cross into the output queue without a
    /// second allocation or byte copy on the audio thread.
    pub fn drain_each(&self, mut f: impl FnMut(PluginEvent)) {
        if self.count.load(Ordering::Acquire) == 0 {
            return;
        }
        if let Ok(mut events) = self.events.lock() {
            for event in events.drain(..) {
                f(event);
            }
            self.count.store(0, Ordering::Release);
            self.payload_bytes.store(0, Ordering::Relaxed);
        }
    }

    /// Queue `event`. Returns `false` when the list is full or over its payload budget, and
    /// the event is dropped.
    pub fn add_event(&self, event: PluginEvent) -> bool {
        match self.events.lock() {
            Ok(mut events) => {
                if events.len() >= MAX_QUEUED_EVENTS {
                    log::warn!(
                        "HostEventList: dropping event, queue full at {MAX_QUEUED_EVENTS} \
                         (is the plugin processing?)"
                    );
                    drop(events);
                    self.recycle(event);
                    return false;
                }
                let queued_payload_bytes = self.payload_bytes.load(Ordering::Relaxed);
                if queued_payload_bytes.saturating_add(event.payload_bytes())
                    > MAX_QUEUED_EVENT_PAYLOAD_BYTES
                {
                    log::warn!(
                        "HostEventList: dropping event, payload budget exceeds \
                         {MAX_QUEUED_EVENT_PAYLOAD_BYTES} bytes"
                    );
                    drop(events);
                    self.recycle(event);
                    return false;
                }
                self.payload_bytes.store(
                    queued_payload_bytes + event.payload_bytes(),
                    Ordering::Relaxed,
                );
                events.push(event);
                self.count.store(events.len(), Ordering::Release);
                log::trace!(
                    "HostEventList: Added event via add_event, total count: {}",
                    events.len()
                );
                true
            }
            Err(_) => {
                log::error!("HostEventList: Failed to lock events for add_event");
                self.recycle(event);
                false
            }
        }
    }

    /// Deep-copy a raw SDK event into the owned list.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn add_raw_event(&self, event: &Event) -> bool {
        let Ok(event) = (unsafe { raw_event_to_plugin_event(event) }) else {
            return false;
        };
        self.add_event(event)
    }
}

impl Default for HostEventList {
    fn default() -> Self {
        Self::new()
    }
}

impl Class for HostEventList {
    type Interfaces = (IEventList,);
}

impl IEventListTrait for HostEventList {
    unsafe fn getEventCount(&self) -> i32 {
        self.count.load(Ordering::Acquire) as i32
    }

    unsafe fn getEvent(&self, index: i32, event: *mut Event) -> i32 {
        if event.is_null() {
            log::warn!("HostEventList: getEvent called with null event pointer");
            return kResultFalse;
        }

        if index < 0 {
            log::warn!(
                "HostEventList: getEvent called with negative index: {}",
                index
            );
            return kResultFalse;
        }

        match self.events.lock() {
            Ok(events) => {
                if let Some(e) = events.get(index as usize) {
                    match plugin_event_to_raw(e) {
                        Ok(raw) => {
                            *event = raw;
                            kResultOk
                        }
                        Err(()) => kResultFalse,
                    }
                } else {
                    log::warn!(
                        "HostEventList: getEvent index {} out of bounds (count: {})",
                        index,
                        events.len()
                    );
                    kResultFalse
                }
            }
            Err(_) => {
                log::error!("HostEventList: Failed to lock events for getEvent");
                kResultFalse
            }
        }
    }

    unsafe fn addEvent(&self, event: *mut Event) -> i32 {
        if event.is_null() {
            log::warn!("HostEventList: addEvent called with null event pointer");
            return kResultFalse;
        }

        match self.events.lock() {
            Ok(mut events) => {
                // Bound what a plugin can emit into the output list in a single block, so a
                // misbehaving plugin can't drive unbounded growth from inside `process()`.
                if events.len() >= MAX_QUEUED_EVENTS {
                    log::warn!(
                        "HostEventList: dropping plugin event, queue full at {MAX_QUEUED_EVENTS}"
                    );
                    return kResultFalse;
                }
                let owned = match raw_event_to_plugin_event(&*event) {
                    Ok(event) => event,
                    Err(()) => return kResultFalse,
                };
                let queued_payload_bytes = self.payload_bytes.load(Ordering::Relaxed);
                if queued_payload_bytes.saturating_add(owned.payload_bytes())
                    > MAX_QUEUED_EVENT_PAYLOAD_BYTES
                {
                    log::warn!(
                        "HostEventList: dropping plugin event, payload budget exceeds \
                         {MAX_QUEUED_EVENT_PAYLOAD_BYTES} bytes"
                    );
                    return kResultFalse;
                }
                self.payload_bytes.store(
                    queued_payload_bytes + owned.payload_bytes(),
                    Ordering::Relaxed,
                );
                events.push(owned);
                self.count.store(events.len(), Ordering::Release);
                log::trace!("HostEventList: Added event, total count: {}", events.len());
                kResultOk
            }
            Err(_) => {
                log::error!("HostEventList: Failed to lock events for addEvent");
                kResultFalse
            }
        }
    }
}

#[allow(non_upper_case_globals, clippy::unnecessary_cast)]
fn plugin_event_to_raw(event: &PluginEvent) -> std::result::Result<Event, ()> {
    use Event_::EventTypes_::*;

    let mut raw: Event = unsafe { std::mem::zeroed() };
    raw.busIndex = event.bus_index;
    raw.sampleOffset = event.sample_offset;
    raw.ppqPosition = event.ppq_position;
    raw.flags = event.flags;
    match &event.data {
        PluginEventData::NoteOn {
            channel,
            pitch,
            tuning,
            velocity,
            length,
            note_id,
        } => {
            raw.r#type = kNoteOnEvent as u16;
            raw.__field0.noteOn = NoteOnEvent {
                channel: *channel,
                pitch: *pitch,
                tuning: *tuning,
                velocity: *velocity,
                length: *length,
                noteId: *note_id,
            };
        }
        PluginEventData::NoteOff {
            channel,
            pitch,
            velocity,
            note_id,
            tuning,
        } => {
            raw.r#type = kNoteOffEvent as u16;
            raw.__field0.noteOff = NoteOffEvent {
                channel: *channel,
                pitch: *pitch,
                velocity: *velocity,
                noteId: *note_id,
                tuning: *tuning,
            };
        }
        PluginEventData::Data { data_type, bytes } => {
            let size = u32::try_from(bytes.len()).map_err(|_| ())?;
            raw.r#type = kDataEvent as u16;
            raw.__field0.data = DataEvent {
                size,
                r#type: *data_type,
                bytes: bytes.as_ptr(),
            };
        }
        PluginEventData::PolyPressure {
            channel,
            pitch,
            pressure,
            note_id,
        } => {
            raw.r#type = kPolyPressureEvent as u16;
            raw.__field0.polyPressure = PolyPressureEvent {
                channel: *channel,
                pitch: *pitch,
                pressure: *pressure,
                noteId: *note_id,
            };
        }
        PluginEventData::NoteExpressionValue {
            type_id,
            note_id,
            value,
        } => {
            raw.r#type = kNoteExpressionValueEvent as u16;
            raw.__field0.noteExpressionValue = NoteExpressionValueEvent {
                typeId: *type_id,
                noteId: *note_id,
                value: *value,
            };
        }
        PluginEventData::NoteExpressionText {
            type_id,
            note_id,
            text,
        } => {
            raw.r#type = kNoteExpressionTextEvent as u16;
            raw.__field0.noteExpressionText = NoteExpressionTextEvent {
                typeId: *type_id,
                noteId: *note_id,
                textLen: u32::try_from(text.len()).map_err(|_| ())?,
                text: text.as_ptr(),
            };
        }
        PluginEventData::NoteExpressionIntValue {
            type_id,
            note_id,
            value,
        } => {
            raw.r#type = kNoteExpressionIntValueEvent as u16;
            raw.__field0.noteExpressionIntValue = NoteExpressionIntValueEvent {
                typeId: *type_id,
                noteId: *note_id,
                value: *value,
            };
        }
        PluginEventData::Chord {
            root,
            bass_note,
            mask,
            text,
        } => {
            raw.r#type = kChordEvent as u16;
            raw.__field0.chord = ChordEvent {
                root: *root,
                bassNote: *bass_note,
                mask: *mask,
                textLen: u16::try_from(text.len()).map_err(|_| ())?,
                text: text.as_ptr(),
            };
        }
        PluginEventData::Scale { root, mask, text } => {
            raw.r#type = kScaleEvent as u16;
            raw.__field0.scale = ScaleEvent {
                root: *root,
                mask: *mask,
                textLen: u16::try_from(text.len()).map_err(|_| ())?,
                text: text.as_ptr(),
            };
        }
        PluginEventData::LegacyMidiCcOut {
            control_number,
            channel,
            value,
            value2,
        } => {
            raw.r#type = kLegacyMIDICCOutEvent as u16;
            // VST3's `int8` is `c_char`, which is signed on macOS/x86 and unsigned on ARM
            // Linux, so these fields must be cast rather than assigned.
            raw.__field0.midiCCOut = LegacyMIDICCOutEvent {
                controlNumber: *control_number,
                channel: *channel as c_char,
                value: *value as c_char,
                value2: *value2 as c_char,
            };
        }
    }
    Ok(raw)
}

#[allow(non_upper_case_globals, clippy::unnecessary_cast)]
unsafe fn raw_event_to_plugin_event(raw: &Event) -> std::result::Result<PluginEvent, ()> {
    use Event_::EventTypes_::*;

    unsafe fn copy_bytes(ptr: *const u8, len: usize) -> std::result::Result<Vec<u8>, ()> {
        if len > MAX_EVENT_PAYLOAD_BYTES || (len != 0 && ptr.is_null()) {
            return Err(());
        }
        Ok(if len == 0 {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec()
        })
    }

    unsafe fn copy_text(ptr: *const u16, len: usize) -> std::result::Result<Vec<u16>, ()> {
        if len > MAX_EVENT_TEXT_UNITS || (len != 0 && ptr.is_null()) {
            return Err(());
        }
        Ok(if len == 0 {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec()
        })
    }

    let data = unsafe {
        match raw.r#type as u32 {
            t if t == kNoteOnEvent as u32 => {
                let value = raw.__field0.noteOn;
                PluginEventData::NoteOn {
                    channel: value.channel,
                    pitch: value.pitch,
                    tuning: value.tuning,
                    velocity: value.velocity,
                    length: value.length,
                    note_id: value.noteId,
                }
            }
            t if t == kNoteOffEvent as u32 => {
                let value = raw.__field0.noteOff;
                PluginEventData::NoteOff {
                    channel: value.channel,
                    pitch: value.pitch,
                    velocity: value.velocity,
                    note_id: value.noteId,
                    tuning: value.tuning,
                }
            }
            t if t == kDataEvent as u32 => {
                let value = raw.__field0.data;
                PluginEventData::Data {
                    data_type: value.r#type,
                    bytes: copy_bytes(value.bytes, usize::try_from(value.size).map_err(|_| ())?)?,
                }
            }
            t if t == kPolyPressureEvent as u32 => {
                let value = raw.__field0.polyPressure;
                PluginEventData::PolyPressure {
                    channel: value.channel,
                    pitch: value.pitch,
                    pressure: value.pressure,
                    note_id: value.noteId,
                }
            }
            t if t == kNoteExpressionValueEvent as u32 => {
                let value = raw.__field0.noteExpressionValue;
                PluginEventData::NoteExpressionValue {
                    type_id: value.typeId,
                    note_id: value.noteId,
                    value: value.value,
                }
            }
            t if t == kNoteExpressionTextEvent as u32 => {
                let value = raw.__field0.noteExpressionText;
                PluginEventData::NoteExpressionText {
                    type_id: value.typeId,
                    note_id: value.noteId,
                    text: copy_text(value.text, usize::try_from(value.textLen).map_err(|_| ())?)?,
                }
            }
            t if t == kNoteExpressionIntValueEvent as u32 => {
                let value = raw.__field0.noteExpressionIntValue;
                PluginEventData::NoteExpressionIntValue {
                    type_id: value.typeId,
                    note_id: value.noteId,
                    value: value.value,
                }
            }
            t if t == kChordEvent as u32 => {
                let value = raw.__field0.chord;
                PluginEventData::Chord {
                    root: value.root,
                    bass_note: value.bassNote,
                    mask: value.mask,
                    text: copy_text(value.text, usize::from(value.textLen))?,
                }
            }
            t if t == kScaleEvent as u32 => {
                let value = raw.__field0.scale;
                PluginEventData::Scale {
                    root: value.root,
                    mask: value.mask,
                    text: copy_text(value.text, usize::from(value.textLen))?,
                }
            }
            t if t == kLegacyMIDICCOutEvent as u32 => {
                let value = raw.__field0.midiCCOut;
                PluginEventData::LegacyMidiCcOut {
                    control_number: value.controlNumber,
                    channel: value.channel as i8,
                    value: value.value as u8,
                    value2: value.value2 as u8,
                }
            }
            _ => return Err(()),
        }
    };
    Ok(PluginEvent {
        bus_index: raw.busIndex,
        sample_offset: raw.sampleOffset,
        ppq_position: raw.ppqPosition,
        flags: raw.flags,
        data,
    })
}

pub fn create_event_list() -> ComWrapper<HostEventList> {
    ComWrapper::new(HostEventList::new())
}

// Parameter Changes implementation
pub struct ParameterChanges {
    /// A pool of queue objects. Entries `[0, used)` are active this block; entries `[used, len)`
    /// are recycled — kept allocated and reused across blocks rather than dropped, so the
    /// steady-state audio path never allocates a `ComWrapper`. The pool only ever grows, bounded
    /// by the number of distinct parameters changed within a single block.
    pub queues: Mutex<Vec<ComWrapper<ParameterValueQueue>>>,
    /// Number of active queues this block (`<= queues.len()`). Mutated only under the `queues`
    /// lock, so the pair stays consistent.
    used: AtomicUsize,
    /// Set by [`Self::reserve_bounded`]: the pool no longer grows, and a queue past it is
    /// refused and counted in `refused` instead.
    bounded: AtomicBool,
    /// Plugin writes refused because the bounded pool or a bounded queue was full, shared with
    /// each bounded queue: one per refused `addParameterData` and one per refused `addPoint`.
    refused: Arc<AtomicU64>,
}

impl Default for ParameterChanges {
    fn default() -> Self {
        Self {
            queues: Mutex::new(Vec::new()),
            used: AtomicUsize::new(0),
            bounded: AtomicBool::new(false),
            refused: Arc::new(AtomicU64::new(0)),
        }
    }
}

impl ParameterChanges {
    /// Host-side: queue a parameter change point for the next process block. The processor
    /// reads these from `inputParameterChanges` during `process()`. Points for the same id
    /// share one queue, keep sample-offset order, and coalesce repeated writes at the same
    /// offset in place. Reuses a pooled queue object rather than allocating, so this is
    /// allocation-free in steady state once the pool has grown (or been bounded via
    /// [`Self::reserve_bounded`]). Returns `false` when a bounded pool or queue refused the point.
    pub fn enqueue(&self, id: u32, sample_offset: i32, value: f64) -> bool {
        let Ok(mut queues) = self.queues.lock() else {
            return false;
        };
        let used = self.used.load(Ordering::Relaxed);
        // Merge into an already-active queue for this id (e.g. several offsets in one block).
        if let Some(q) = queues[..used].iter().find(|q| q.param_id() == id) {
            return q.insert_point(sample_offset, value);
        }
        // Otherwise activate a slot: recycle a pooled queue if one exists, else grow once unless
        // the pool is bounded (which refuses the parameter rather than allocating).
        if used < queues.len() {
            queues[used].reset(id);
            if queues[used].insert_point(sample_offset, value) {
                self.used.store(used + 1, Ordering::Relaxed);
                return true;
            }
            return false;
        }
        if self.bounded.load(Ordering::Relaxed) {
            self.refused.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let q = ComWrapper::new(ParameterValueQueue::new(id));
        let inserted = q.insert_point(sample_offset, value);
        queues.push(q);
        if inserted {
            self.used.store(used + 1, Ordering::Relaxed);
        }
        inserted
    }

    /// Forget all queued changes. Call after each `process()` block so values don't re-stick.
    /// Only resets the active count — the queue objects are retained for reuse (their points are
    /// cleared when a slot is recycled), so this allocates and drops nothing.
    pub fn clear_all(&self) {
        self.used.store(0, Ordering::Relaxed);
    }

    /// Replace the pool with `queues` queues of `points` points each, all allocated here, and
    /// stop it growing: from now on a plugin's `addParameterData` past the pool, or `addPoint`
    /// past a queue's points, is refused and counted (see [`Self::refused`]) rather than
    /// allocating. It allocates and frees, so call it off the audio thread, between blocks.
    /// Each queue's lock is taken once here, so its first lock in a block makes nothing.
    pub fn reserve_bounded(&self, queues: usize, points: usize) {
        let pool: Vec<_> = (0..queues)
            .map(|_| {
                let q = ParameterValueQueue::bounded(points, Arc::clone(&self.refused));
                drop(q.points.lock());
                ComWrapper::new(q)
            })
            .collect();
        let mut guard = self.queues.lock().unwrap_or_else(|p| p.into_inner());
        let old = std::mem::replace(&mut *guard, pool);
        self.used.store(0, Ordering::Relaxed);
        self.bounded.store(true, Ordering::Relaxed);
        drop(guard);
        drop(old);
    }

    /// Plugin writes refused since this was made, because the pool [`Self::reserve_bounded`]
    /// made, or one of its queues, was full.
    pub fn refused(&self) -> u64 {
        self.refused.load(Ordering::Relaxed)
    }

    /// Visit every point the plugin wrote into the active queues for this block.
    ///
    /// The callback runs while the small queue/point mutexes are held, so it must stay
    /// allocation-free and non-blocking. This is used immediately after `process()` to copy
    /// processor-originated automation into the host's bounded feedback queue.
    pub fn for_each_active_point(&self, mut f: impl FnMut(u32, i32, f64)) {
        if self.used.load(Ordering::Acquire) == 0 {
            return;
        }
        let queues = self.queues.lock().unwrap_or_else(|p| p.into_inner());
        let used = self.used.load(Ordering::Relaxed).min(queues.len());
        for queue in &queues[..used] {
            let id = queue.param_id();
            let points = queue.points.lock().unwrap_or_else(|p| p.into_inner());
            for &(offset, value) in points.iter() {
                f(id, offset, value);
            }
        }
    }
}

impl Class for ParameterChanges {
    type Interfaces = (IParameterChanges,);
}

impl IParameterChangesTrait for ParameterChanges {
    unsafe fn getParameterCount(&self) -> i32 {
        // Only the active slots, not the recycled pool capacity.
        self.used.load(Ordering::Acquire) as i32
    }

    unsafe fn getParameterData(&self, index: i32) -> *mut IParamValueQueue {
        if index < 0 {
            log::warn!(
                "Internal ParameterChanges: getParameterData called with negative index: {}",
                index
            );
            return ptr::null_mut();
        }

        match self.queues.lock() {
            Ok(queues) => {
                let used = self.used.load(Ordering::Relaxed);
                if (index as usize) < used {
                    let queue = &queues[index as usize];
                    match queue.as_com_ref::<IParamValueQueue>() {
                        Some(ptr) => {
                            log::trace!("Internal ParameterChanges: getParameterData returning queue for index {}", index);
                            ptr.as_ptr()
                        }
                        None => {
                            log::error!("Internal ParameterChanges: Failed to convert queue to COM pointer for index {}", index);
                            ptr::null_mut()
                        }
                    }
                } else {
                    log::warn!("Internal ParameterChanges: getParameterData index {} out of bounds (count: {})", index, used);
                    ptr::null_mut()
                }
            }
            Err(_) => {
                log::error!(
                    "Internal ParameterChanges: Failed to lock queues for getParameterData"
                );
                ptr::null_mut()
            }
        }
    }

    unsafe fn addParameterData(&self, id: *const u32, index: *mut i32) -> *mut IParamValueQueue {
        if id.is_null() {
            log::warn!("Internal ParameterChanges: addParameterData called with null id pointer");
            return ptr::null_mut();
        }

        let param_id = *id;

        match self.queues.lock() {
            Ok(mut queues) => {
                let used = self.used.load(Ordering::Relaxed);
                // Reuse an already-active queue for this parameter if present.
                for (i, queue) in queues[..used].iter().enumerate() {
                    if queue.param_id() == param_id {
                        if !index.is_null() {
                            *index = i as i32;
                        }
                        log::trace!(
                            "Internal ParameterChanges: Found existing queue for parameter {}",
                            param_id
                        );
                        return queue
                            .as_com_ref::<IParamValueQueue>()
                            .map(|ptr| ptr.as_ptr())
                            .unwrap_or_else(|| {
                                log::error!("Internal ParameterChanges: Failed to convert existing queue to COM pointer");
                                ptr::null_mut()
                            });
                    }
                }

                // Activate a slot: recycle a pooled queue if one exists, else grow once, unless
                // the pool is bounded, which refuses the parameter rather than allocating.
                if used == queues.len() {
                    if self.bounded.load(Ordering::Relaxed) {
                        self.refused.fetch_add(1, Ordering::Relaxed);
                        return ptr::null_mut();
                    }
                    queues.push(ComWrapper::new(ParameterValueQueue::new(param_id)));
                } else {
                    queues[used].reset(param_id);
                }
                let queue_ptr = queues[used]
                    .as_com_ref::<IParamValueQueue>()
                    .map(|ptr| ptr.as_ptr())
                    .unwrap_or_else(|| {
                        log::error!(
                            "Internal ParameterChanges: Failed to convert new queue to COM pointer"
                        );
                        ptr::null_mut()
                    });

                if !index.is_null() {
                    *index = used as i32;
                }

                self.used.store(used + 1, Ordering::Relaxed);
                log::trace!(
                    "Internal ParameterChanges: Activated queue for parameter {}, active count: {}",
                    param_id,
                    used + 1
                );
                queue_ptr
            }
            Err(_) => {
                log::error!(
                    "Internal ParameterChanges: Failed to lock queues for addParameterData"
                );
                ptr::null_mut()
            }
        }
    }
}

// Parameter Value Queue implementation
pub struct ParameterValueQueue {
    // Atomic so a pooled queue can be re-targeted to a different parameter (see `reset`) without
    // dropping and reallocating the ComWrapper each block.
    pub param_id: AtomicU32,
    pub points: Mutex<Vec<(i32, f64)>>, // sample offset, value
    /// A bounded queue's point capacity and the counter its refusals go to; `None` grows.
    bound: Option<(usize, Arc<AtomicU64>)>,
}

impl ParameterValueQueue {
    pub fn new(param_id: u32) -> Self {
        Self {
            param_id: AtomicU32::new(param_id),
            points: Mutex::new(Vec::new()),
            bound: None,
        }
    }

    /// A queue holding at most `points` points, all allocated here; `addPoint` past them is
    /// refused and counted in `refused`.
    fn bounded(points: usize, refused: Arc<AtomicU64>) -> Self {
        Self {
            param_id: AtomicU32::new(0),
            points: Mutex::new(Vec::with_capacity(points)),
            bound: Some((points, refused)),
        }
    }

    /// This queue's current parameter id.
    pub fn param_id(&self) -> u32 {
        self.param_id.load(Ordering::Relaxed)
    }

    /// Re-target a pooled queue to a new parameter, clearing its points in place (keeping the
    /// `points` Vec's capacity). Used when recycling a queue object for a different parameter so
    /// the steady-state path allocates nothing.
    fn reset(&self, param_id: u32) {
        self.param_id.store(param_id, Ordering::Relaxed);
        if let Ok(mut points) = self.points.lock() {
            points.clear();
        }
    }

    /// Insert a point keeping sample-offset order (safe host-side population, mirroring the
    /// COM `addPoint`). Repeated writes at the same `sample_offset` coalesce in place; new
    /// distinct offsets past a bounded queue's capacity are refused and counted in `refused`.
    fn insert_point(&self, sample_offset: i32, value: f64) -> bool {
        let mut points = self.points.lock().unwrap_or_else(|p| p.into_inner());
        Self::insert_point_locked(&mut points, &self.bound, sample_offset, value).is_some()
    }

    fn insert_point_locked(
        points: &mut Vec<(i32, f64)>,
        bound: &Option<(usize, Arc<AtomicU64>)>,
        sample_offset: i32,
        value: f64,
    ) -> Option<usize> {
        if let Some(last) = points.last_mut() {
            if last.0 == sample_offset {
                last.1 = value;
                return Some(points.len() - 1);
            }
            if last.0 < sample_offset {
                if let Some((capacity, refused)) = bound {
                    if points.len() >= *capacity {
                        refused.fetch_add(1, Ordering::Relaxed);
                        return None;
                    }
                }
                points.push((sample_offset, value));
                return Some(points.len() - 1);
            }
        }
        match points.binary_search_by_key(&sample_offset, |&(off, _)| off) {
            Ok(idx) => {
                points[idx].1 = value;
                Some(idx)
            }
            Err(pos) => {
                if let Some((capacity, refused)) = bound {
                    if points.len() >= *capacity {
                        refused.fetch_add(1, Ordering::Relaxed);
                        return None;
                    }
                }
                points.insert(pos, (sample_offset, value));
                Some(pos)
            }
        }
    }
}

impl Class for ParameterValueQueue {
    type Interfaces = (IParamValueQueue,);
}

impl IParamValueQueueTrait for ParameterValueQueue {
    unsafe fn getParameterId(&self) -> u32 {
        self.param_id.load(Ordering::Relaxed)
    }

    unsafe fn getPointCount(&self) -> i32 {
        // These run as COM FFI callbacks; a panic (e.g. from `.unwrap()` on a poisoned
        // lock) would unwind across the C++ boundary — UB. Recover the lock instead.
        self.points.lock().unwrap_or_else(|p| p.into_inner()).len() as i32
    }

    unsafe fn getPoint(&self, index: i32, sample_offset: *mut i32, value: *mut f64) -> i32 {
        if let Some((offset, val)) = self
            .points
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(index as usize)
        {
            if !sample_offset.is_null() {
                *sample_offset = *offset;
            }
            if !value.is_null() {
                *value = *val;
            }
            kResultOk
        } else {
            kResultFalse
        }
    }

    unsafe fn addPoint(&self, sample_offset: i32, value: f64, index: *mut i32) -> i32 {
        let mut points = self.points.lock().unwrap_or_else(|p| p.into_inner());
        let Some(insert_pos) =
            Self::insert_point_locked(&mut points, &self.bound, sample_offset, value)
        else {
            return kResultFalse;
        };

        if !index.is_null() {
            *index = insert_pos as i32;
        }

        kResultOk
    }
}

#[cfg(test)]
mod host_attr_tests {
    use super::*;

    #[test]
    fn attribute_list_round_trips_each_type() {
        let list = HostAttributeList::new();
        list.put("i".into(), AttrValue::Int(42));
        list.put("f".into(), AttrValue::Float(1.5));
        list.put("s".into(), AttrValue::Str(vec![72, 105])); // "Hi"
        list.put("b".into(), AttrValue::Bin(vec![1, 2, 3]));

        assert_eq!(list.get_value("i"), Some(AttrValue::Int(42)));
        assert_eq!(list.get_value("f"), Some(AttrValue::Float(1.5)));
        assert_eq!(list.get_value("s"), Some(AttrValue::Str(vec![72, 105])));
        assert_eq!(list.get_value("b"), Some(AttrValue::Bin(vec![1, 2, 3])));
        assert_eq!(list.get_value("missing"), None);
    }

    #[test]
    fn attribute_list_get_string_rejects_sub_code_unit_buffers_without_writing() {
        let list = create_host_attribute_list();
        list.put("s".into(), AttrValue::Str(vec![72, 105]));
        let ptr = list.to_com_ptr::<IAttributeList>().unwrap();
        let key = std::ffi::CString::new("s").unwrap();

        let mut sentinel = [0xBEEFu16; 2];
        unsafe {
            assert_eq!(
                ptr.getString(key.as_ptr(), sentinel.as_mut_ptr(), 0),
                kInvalidArgument
            );
            assert_eq!(sentinel, [0xBEEF, 0xBEEF]);

            assert_eq!(
                ptr.getString(key.as_ptr(), sentinel.as_mut_ptr(), 1),
                kInvalidArgument
            );
            assert_eq!(sentinel, [0xBEEF, 0xBEEF]);

            assert_eq!(
                ptr.getString(key.as_ptr(), sentinel.as_mut_ptr(), 2),
                kResultOk
            );
            assert_eq!(sentinel[0], 0);
            assert_eq!(sentinel[1], 0xBEEF);
        }
    }
}

#[cfg(test)]
mod component_handler_tests {
    use super::*;
    use crate::plugin::{ContextMenuItem, HostNotification, ParameterEdit, ParameterEditKind};

    struct TestContextMenuTarget {
        calls: Arc<Mutex<Vec<i32>>>,
    }

    impl Class for TestContextMenuTarget {
        type Interfaces = (IContextMenuTarget,);
    }

    impl IContextMenuTargetTrait for TestContextMenuTarget {
        unsafe fn executeMenuItem(&self, tag: i32) -> tresult {
            self.calls
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push(tag);
            kResultOk
        }
    }

    fn context_menu_item(name: &str, tag: i32, flags: i32) -> IContextMenuItem {
        let mut item = IContextMenuItem {
            name: [0; 128],
            tag,
            flags,
        };
        for (destination, source) in item.name.iter_mut().zip(name.encode_utf16()) {
            *destination = source;
        }
        item
    }

    #[test]
    fn captures_begin_perform_end_in_order_and_drains() {
        let handler = ComponentHandler::new(Arc::new(Mutex::new(Vec::new())));

        // Drive a full gesture: mouse-down, two drag values, mouse-up.
        unsafe {
            handler.beginEdit(5);
            handler.performEdit(5, 0.25);
            handler.performEdit(5, 0.5);
            handler.endEdit(5);
        }

        let edits = handler.take_parameter_edits();
        assert_eq!(
            edits,
            vec![
                ParameterEdit {
                    id: 5,
                    kind: ParameterEditKind::BeginGesture,
                    value: None,
                },
                ParameterEdit {
                    id: 5,
                    kind: ParameterEditKind::ValueChange,
                    value: Some(0.25),
                },
                ParameterEdit {
                    id: 5,
                    kind: ParameterEditKind::ValueChange,
                    value: Some(0.5),
                },
                ParameterEdit {
                    id: 5,
                    kind: ParameterEditKind::EndGesture,
                    value: None,
                },
            ]
        );

        // The drain empties the buffer; the value-change sink still mirrors the performEdits.
        assert!(handler.take_parameter_edits().is_empty());
        assert_eq!(
            *handler.parameter_changes.lock().unwrap(),
            vec![(5, 0.25), (5, 0.5)]
        );
    }

    /// Both editor-feedback buffers are drained only by an optional host poll, so a host that
    /// never polls must not be able to grow them without bound — dragging a knob emits one
    /// `performEdit` (and one gesture event) per UI frame, for as long as the editor is open.
    #[test]
    fn editor_feedback_is_capped_when_the_host_never_polls() {
        let handler = ComponentHandler::new(Arc::new(Mutex::new(Vec::new())));

        // Simulate a very long drag: far more edits than the cap, never polled.
        unsafe {
            for i in 0..(MAX_EDITOR_FEEDBACK * 2) {
                handler.performEdit(7, (i % 100) as f64 / 100.0);
            }
        }

        assert_eq!(
            handler.parameter_changes.lock().unwrap().len(),
            MAX_EDITOR_FEEDBACK,
            "the value-change sink must stop at the cap, not grow with the drag"
        );
        let edits = handler.take_parameter_edits();
        assert_eq!(
            edits.len(),
            MAX_EDITOR_FEEDBACK,
            "the gesture log must stop at the cap too"
        );
        assert_eq!(
            handler.edit_refusals(),
            MAX_EDITOR_FEEDBACK as u64,
            "each gesture refused at the cap is counted"
        );

        // Draining keeps the buffer's capacity, so the next gesture doesn't reallocate on the
        // COM callback path.
        assert!(handler.take_parameter_edits().is_empty());
        assert!(handler.edits.lock().unwrap().capacity() >= MAX_EDITOR_FEEDBACK);
    }

    #[test]
    fn handler2_requests_are_ordered_and_report_backpressure() {
        let handler = ComponentHandler::new(Arc::new(Mutex::new(Vec::new())));
        unsafe {
            assert_eq!(handler.setDirty(1), kResultOk);
            assert_eq!(handler.requestOpenEditor(c"editor".as_ptr()), kResultOk);
            assert_eq!(handler.startGroupEdit(), kResultOk);
            assert_eq!(handler.finishGroupEdit(), kResultOk);
        }
        let notifications = handler.take_host_notifications();
        assert_eq!(
            notifications,
            vec![
                HostNotification::DirtyChanged(true),
                HostNotification::OpenEditorRequested {
                    name: Some("editor".to_string())
                },
                HostNotification::GroupEditStarted,
                HostNotification::GroupEditFinished,
            ]
        );

        unsafe {
            for _ in 0..MAX_HOST_NOTIFICATIONS {
                assert_eq!(handler.setDirty(0), kResultOk);
            }
            assert_eq!(handler.setDirty(1), kResultFalse);
        }
        assert_eq!(
            handler.take_host_notifications().len(),
            MAX_HOST_NOTIFICATIONS
        );
    }

    /// The control link reads `setDirty(true)` from the flag, not the queue, so a full queue
    /// that refuses the call still raises it, and `setDirty(false)` never does. Breaks by
    /// raising the flag only when the queue takes the notification.
    #[test]
    fn set_dirty_raises_the_shared_flag_even_when_the_queue_refuses() {
        let handler = ComponentHandler::new(Arc::new(Mutex::new(Vec::new())));
        let dirty = handler.dirty_flag();
        unsafe {
            for _ in 0..MAX_HOST_NOTIFICATIONS {
                assert_eq!(handler.setDirty(0), kResultOk);
            }
        }
        assert!(!dirty.load(Ordering::Acquire), "setDirty(false) raised it");
        unsafe { assert_eq!(handler.setDirty(1), kResultFalse) };
        assert!(dirty.swap(false, Ordering::AcqRel));
    }

    #[test]
    fn handler3_context_menu_preserves_items_and_executes_plugin_target() {
        let handler = ComponentHandler::new(Arc::new(Mutex::new(Vec::new())));
        let handler_wrapper = ComWrapper::new(handler);
        assert!(
            handler_wrapper.as_com_ref::<IComponentHandler3>().is_some(),
            "controllers must be able to query IComponentHandler3"
        );

        let calls = Arc::new(Mutex::new(Vec::new()));
        let target = ComWrapper::new(TestContextMenuTarget {
            calls: calls.clone(),
        });
        let target = target.as_com_ref::<IContextMenuTarget>().unwrap();
        let parameter_id = 42;
        let menu = unsafe {
            handler_wrapper.createContextMenu(
                std::ptr::NonNull::<IPlugView>::dangling().as_ptr(),
                &parameter_id,
            )
        };
        let menu = unsafe { ComPtr::<IContextMenu>::from_raw(menu) }.unwrap();
        let reset = context_menu_item("Reset", 17, 0);
        let separator = context_menu_item("", 0, IContextMenuItem_::Flags_::kIsSeparator as i32);
        unsafe {
            assert_eq!(menu.addItem(&reset, target.as_ptr()), kResultOk);
            assert_eq!(menu.addItem(&separator, ptr::null_mut()), kResultOk);
            assert_eq!(menu.getItemCount(), 2);
            let mut returned = context_menu_item("", 0, 0);
            let mut returned_target = ptr::null_mut();
            assert_eq!(
                menu.getItem(0, &mut returned, &mut returned_target),
                kResultOk
            );
            assert_eq!(
                crate::internal::utils::vst_string_to_string(&returned.name),
                "Reset"
            );
            assert_eq!(returned.tag, 17);
            assert!(!returned_target.is_null());
            drop(ComPtr::<IContextMenuTarget>::from_raw(returned_target));
            assert_eq!(menu.popup(11, 23), kResultOk);
        }
        drop(menu);

        let notifications = handler_wrapper.take_host_notifications();
        let (menu_id, items) = match notifications.as_slice() {
            [HostNotification::ContextMenuRequested {
                menu_id,
                parameter_id: Some(42),
                x: 11,
                y: 23,
                items,
            }] => (*menu_id, items),
            other => panic!("unexpected context-menu notification: {other:?}"),
        };
        assert_eq!(
            items,
            &[
                ContextMenuItem {
                    item_id: 0,
                    name: "Reset".to_string(),
                    tag: 17,
                    flags: 0,
                },
                ContextMenuItem {
                    item_id: 1,
                    name: String::new(),
                    tag: 0,
                    flags: IContextMenuItem_::Flags_::kIsSeparator as i32,
                },
            ]
        );
        assert!(items[1].is_separator());

        handler_wrapper
            .execute_context_menu_item(menu_id, 0)
            .unwrap();
        assert_eq!(*calls.lock().unwrap(), vec![17]);
        assert!(
            handler_wrapper
                .execute_context_menu_item(menu_id, 0)
                .is_err(),
            "a popup can only be completed once"
        );
    }

    #[test]
    fn handler3_rejects_invalid_views_and_releases_dismissed_targets() {
        let handler = ComponentHandler::new(Arc::new(Mutex::new(Vec::new())));
        assert!(unsafe { handler.createContextMenu(ptr::null_mut(), ptr::null()) }.is_null());

        let menu = unsafe {
            handler.createContextMenu(
                std::ptr::NonNull::<IPlugView>::dangling().as_ptr(),
                ptr::null(),
            )
        };
        let menu = unsafe { ComPtr::<IContextMenu>::from_raw(menu) }.unwrap();
        let separator = context_menu_item("", 0, IContextMenuItem_::Flags_::kIsSeparator as i32);
        unsafe {
            assert_eq!(menu.addItem(&separator, ptr::null_mut()), kResultOk);
            assert_eq!(menu.popup(0, 0), kResultOk);
        }
        let notification = handler.take_host_notifications().pop().unwrap();
        let HostNotification::ContextMenuRequested { menu_id, .. } = notification else {
            panic!("expected context-menu notification");
        };
        handler.dismiss_context_menu(menu_id).unwrap();
        assert!(handler.dismiss_context_menu(menu_id).is_err());
    }

    #[test]
    fn unit_handler_requests_are_ordered_and_preserve_whole_list_changes() {
        let handler = ComponentHandler::new(Arc::new(Mutex::new(Vec::new())));
        unsafe {
            assert_eq!(handler.notifyUnitSelection(7), kResultOk);
            assert_eq!(handler.notifyProgramListChange(11, 3), kResultOk);
            assert_eq!(handler.notifyProgramListChange(11, -1), kResultOk);
            assert_eq!(handler.notifyUnitByBusChange(), kResultOk);
        }
        let notifications = handler.take_host_notifications();
        assert_eq!(
            notifications,
            vec![
                HostNotification::UnitSelectionChanged { unit_id: 7 },
                HostNotification::ProgramListChanged {
                    list_id: 11,
                    program_index: Some(3),
                },
                HostNotification::ProgramListChanged {
                    list_id: 11,
                    program_index: None,
                },
                HostNotification::UnitByBusChanged,
            ]
        );
        assert!(!notifications[0].invalidates_unit_cache());
        assert!(notifications[1..]
            .iter()
            .all(HostNotification::invalidates_unit_cache));
        assert!(handler.take_host_notifications().is_empty());
    }

    /// `restartComponent` is how a plugin tells the host something about it changed. Every flag
    /// used to be acknowledged and dropped; they must survive until the host drains them.
    #[test]
    fn restart_flags_accumulate_until_drained() {
        use vst3::Steinberg::Vst::RestartFlags_ as Flags;
        let handler = ComponentHandler::new(Arc::new(Mutex::new(Vec::new())));
        assert!(handler.take_restart_flags().is_empty());

        // Two separate restarts, e.g. a preset load followed by a mode switch.
        unsafe {
            handler.restartComponent(Flags::kParamValuesChanged | Flags::kParamTitlesChanged);
            handler.restartComponent(Flags::kLatencyChanged);
        }

        let flags = handler.take_restart_flags();
        assert!(flags.param_values_changed());
        assert!(flags.param_titles_changed());
        assert!(flags.latency_changed());
        assert!(!flags.io_changed());

        // Draining clears them, so the host doesn't act on the same request twice.
        assert!(handler.take_restart_flags().is_empty());

        // A plugin that spams restarts while nothing polls costs one word, not a queue.
        unsafe {
            for _ in 0..10_000 {
                handler.restartComponent(Flags::kIoChanged);
            }
        }
        let flags = handler.take_restart_flags();
        assert!(flags.io_changed());
        assert_eq!(flags.bits(), Flags::kIoChanged);
    }
}

#[cfg(test)]
mod host_application_tests {
    use super::*;

    #[test]
    fn interface_support_reports_plugin_side_interfaces_only() {
        let host = create_host_application()
            .to_com_ptr::<IPlugInterfaceSupport>()
            .unwrap();
        unsafe {
            let mut process_context = IProcessContextRequirements::IID;
            assert_eq!(
                host.isPlugInterfaceSupported(&mut process_context as *mut _ as *const TUID,),
                kResultTrue
            );
            let mut remap_param_id = IRemapParamID::IID;
            assert_eq!(
                host.isPlugInterfaceSupported(&mut remap_param_id as *mut _ as *const TUID),
                kResultTrue
            );

            let mut component_handler = IComponentHandler::IID;
            assert_eq!(
                host.isPlugInterfaceSupported(&mut component_handler as *mut _ as *const TUID,),
                kResultFalse
            );
            assert_eq!(
                host.isPlugInterfaceSupported(ptr::null_mut()),
                kInvalidArgument
            );
        }
    }

    #[test]
    fn create_instance_requires_matching_class_and_interface_ids() {
        let host = create_host_application()
            .to_com_ptr::<IHostApplication>()
            .unwrap();
        unsafe {
            let mut message_cid = IMessage::IID;
            let mut message_iid = IMessage::IID;
            let mut raw = ptr::null_mut();
            assert_eq!(
                host.createInstance(
                    &mut message_cid as *mut _ as *mut TUID,
                    &mut message_iid as *mut _ as *mut TUID,
                    &mut raw,
                ),
                kResultTrue
            );
            assert!(!raw.is_null());
            drop(ComPtr::<IMessage>::from_raw(raw.cast::<IMessage>()));

            let mut attributes_iid = IAttributeList::IID;
            raw = std::ptr::NonNull::<std::ffi::c_void>::dangling().as_ptr();
            assert_eq!(
                host.createInstance(
                    &mut message_cid as *mut _ as *mut TUID,
                    &mut attributes_iid as *mut _ as *mut TUID,
                    &mut raw,
                ),
                kNoInterface
            );
            assert!(raw.is_null());

            assert_eq!(
                host.createInstance(
                    ptr::null_mut(),
                    &mut message_iid as *mut _ as *mut TUID,
                    &mut raw,
                ),
                kInvalidArgument
            );
        }
    }

    #[test]
    fn progress_callbacks_are_bounded_ordered_and_polled() {
        use crate::plugin::{HostNotification, ProgressKind};

        let host = ComWrapper::new(ComponentHandler::new(Arc::new(Mutex::new(Vec::new()))));
        let progress = host
            .to_com_ptr::<IComponentHandler>()
            .unwrap()
            .cast::<IProgress>()
            .expect("SDK query path");
        let description: Vec<u16> = "Loading samples\0".encode_utf16().collect();
        let mut id = 0;
        unsafe {
            assert_eq!(
                progress.start(
                    IProgress_::ProgressType_::AsyncStateRestoration,
                    description.as_ptr(),
                    &mut id,
                ),
                kResultOk
            );
            assert_ne!(id, 0);
            assert_eq!(progress.update(id, 0.5), kResultOk);
            assert_eq!(progress.finish(id), kResultOk);
            assert_eq!(progress.update(id, 0.75), kResultFalse);
            assert_eq!(progress.update(u64::MAX, 0.5), kResultFalse);
            assert_eq!(progress.update(id, f64::NAN), kInvalidArgument);
        }
        assert_eq!(
            host.take_host_notifications(),
            vec![
                HostNotification::ProgressStarted {
                    id,
                    kind: ProgressKind::AsyncStateRestoration,
                    description: Some("Loading samples".to_string()),
                },
                HostNotification::ProgressUpdated {
                    id,
                    value: crate::plugin::ProgressValue::new(0.5).unwrap(),
                },
                HostNotification::ProgressFinished { id },
            ]
        );
    }

    #[test]
    fn progress_reports_backpressure_instead_of_false_success() {
        let host = ComWrapper::new(ComponentHandler::new(Arc::new(Mutex::new(Vec::new()))));
        let progress = host
            .to_com_ptr::<IComponentHandler>()
            .unwrap()
            .cast::<IProgress>()
            .expect("SDK query path");
        let mut id = 0;
        unsafe {
            assert_eq!(
                progress.start(
                    IProgress_::ProgressType_::UIBackgroundTask,
                    ptr::null(),
                    &mut id,
                ),
                kResultOk
            );
            for _ in 1..MAX_HOST_NOTIFICATIONS {
                assert_eq!(progress.update(id, 0.25), kResultOk);
            }
            assert_eq!(progress.update(id, 0.5), kResultFalse);
            assert_eq!(progress.finish(id), kResultFalse);
        }
        assert_eq!(host.take_host_notifications().len(), MAX_HOST_NOTIFICATIONS);
        unsafe {
            assert_eq!(progress.finish(id), kResultOk);
        }
    }
}

#[cfg(test)]
mod connection_proxy_tests {
    use super::*;

    /// Records each delivered message's id and its `"value"` int attribute.
    #[derive(Default)]
    struct RecordingConnectionPoint {
        received: Mutex<Vec<(String, Option<i64>)>>,
    }

    impl RecordingConnectionPoint {
        fn received(&self) -> Vec<(String, Option<i64>)> {
            self.received.lock().unwrap().clone()
        }
    }

    impl Class for RecordingConnectionPoint {
        type Interfaces = (IConnectionPoint,);
    }

    impl IConnectionPointTrait for RecordingConnectionPoint {
        unsafe fn connect(&self, _other: *mut IConnectionPoint) -> tresult {
            kResultOk
        }

        unsafe fn disconnect(&self, _other: *mut IConnectionPoint) -> tresult {
            kResultOk
        }

        unsafe fn notify(&self, message: *mut IMessage) -> tresult {
            let message = ComRef::from_raw(message).expect("non-null message");
            let id = message.getMessageID();
            let id = if id.is_null() {
                String::new()
            } else {
                CStr::from_ptr(id).to_string_lossy().into_owned()
            };
            let attributes = ComRef::from_raw(message.getAttributes()).expect("attributes");
            let mut value = 0i64;
            let value =
                (attributes.getInt(c"value".as_ptr(), &mut value) == kResultOk).then_some(value);
            self.received.lock().unwrap().push((id, value));
            kResultOk
        }
    }

    /// An `IMessage` the plugin implemented itself, not one from the host's `createInstance`.
    struct ForeignMessage;

    impl Class for ForeignMessage {
        type Interfaces = (IMessage,);
    }

    impl IMessageTrait for ForeignMessage {
        unsafe fn getMessageID(&self) -> FIDString {
            c"foreign".as_ptr()
        }
        unsafe fn setMessageID(&self, _id: FIDString) {}
        unsafe fn getAttributes(&self) -> *mut IAttributeList {
            ptr::null_mut()
        }
    }

    /// A proxy gated to the calling thread, plus the endpoint it forwards to.
    fn proxy_with_destination() -> (ConnectionProxy, ComWrapper<RecordingConnectionPoint>) {
        let destination = ComWrapper::new(RecordingConnectionPoint::default());
        let destination_ptr = destination
            .to_com_ptr::<IConnectionPoint>()
            .expect("RecordingConnectionPoint declares IConnectionPoint");
        let proxy = ConnectionProxy::new(destination_ptr, thread::current().id(), "test");
        (proxy, destination)
    }

    /// A host message with `id` and a `"value"` int attribute.
    fn message(id: &CStr, value: i64) -> ComPtr<IMessage> {
        let message = create_host_message().to_com_ptr::<IMessage>().unwrap();
        unsafe {
            set(&message, id, value);
        }
        message
    }

    unsafe fn set(message: &ComPtr<IMessage>, id: &CStr, value: i64) {
        message.setMessageID(id.as_ptr());
        ComRef::from_raw(message.getAttributes())
            .unwrap()
            .setInt(c"value".as_ptr(), value);
    }

    /// Run `notify` on another thread, as a plugin's processor or worker thread would.
    fn notify_off_thread(proxy: &ConnectionProxy, message: *mut IMessage) -> tresult {
        let message = message as usize;
        thread::scope(|scope| {
            scope
                .spawn(|| unsafe { proxy.notify(message as *mut IMessage) })
                .join()
                .expect("notify never panics")
        })
    }

    #[test]
    fn forwards_on_the_control_thread_at_once() {
        let (proxy, destination) = proxy_with_destination();
        let message = message(c"now", 1);

        assert_eq!(unsafe { proxy.notify(message.as_ptr()) }, kResultOk);
        assert_eq!(destination.received(), [("now".to_string(), Some(1))]);
    }

    /// LSP Plugins reports its latency from a worker thread; the message has to reach the
    /// controller on the control thread instead of being lost.
    #[test]
    fn an_off_thread_message_is_delivered_on_the_next_pump() {
        let (proxy, destination) = proxy_with_destination();
        let message = message(c"latency", 240);

        assert_eq!(notify_off_thread(&proxy, message.as_ptr()), kResultOk);
        assert!(destination.received().is_empty());

        assert_eq!(proxy.deliver_queued(), 1);
        assert_eq!(destination.received(), [("latency".to_string(), Some(240))]);
        assert_eq!(proxy.deliver_queued(), 0);
        assert_eq!(proxy.dropped_message_count(), 0);
    }

    /// Plugins reuse one message object for every send; each queued copy keeps what the
    /// message held when it was sent.
    #[test]
    fn a_queued_message_is_a_copy_taken_at_notify_time() {
        let (proxy, destination) = proxy_with_destination();
        let message = message(c"first", 1);

        notify_off_thread(&proxy, message.as_ptr());
        unsafe {
            set(&message, c"second", 2);
        }
        notify_off_thread(&proxy, message.as_ptr());
        drop(message);

        assert_eq!(proxy.deliver_queued(), 2);
        assert_eq!(
            destination.received(),
            [
                ("first".to_string(), Some(1)),
                ("second".to_string(), Some(2))
            ]
        );
    }

    #[test]
    fn delivery_does_nothing_off_the_control_thread() {
        let (proxy, destination) = proxy_with_destination();
        let message = message(c"queued", 1);
        notify_off_thread(&proxy, message.as_ptr());

        let delivered =
            thread::scope(|scope| scope.spawn(|| proxy.deliver_queued()).join().unwrap());
        assert_eq!(delivered, 0);
        assert!(destination.received().is_empty());
        assert_eq!(proxy.deliver_queued(), 1);
    }

    #[test]
    fn a_full_queue_rejects_excess_messages_and_counts_them() {
        let (proxy, destination) = proxy_with_destination();
        let message = message(c"meter", 0);
        for value in 0..MAX_QUEUED_MESSAGES as i64 {
            unsafe {
                set(&message, c"meter", value);
            }
            assert_eq!(notify_off_thread(&proxy, message.as_ptr()), kResultOk);
        }
        // Further off-thread sends are rejected immediately without blocking or dropping
        // queued entries on the sending thread.
        for value in MAX_QUEUED_MESSAGES as i64..(MAX_QUEUED_MESSAGES as i64 + 2) {
            unsafe {
                set(&message, c"meter", value);
            }
            assert_eq!(notify_off_thread(&proxy, message.as_ptr()), kResultFalse);
        }

        let stats = proxy.stats();
        assert_eq!(stats.queued, MAX_QUEUED_MESSAGES as u64);
        assert_eq!(stats.dropped_full, 2);
        assert_eq!(proxy.dropped_message_count(), 2);
        assert_eq!(proxy.deliver_queued(), MAX_QUEUED_MESSAGES);
        assert_eq!(proxy.pending_bytes(), 0);
        let received = destination.received();
        assert_eq!(received.first(), Some(&("meter".to_string(), Some(0))));
        assert_eq!(
            received.last(),
            Some(&("meter".to_string(), Some(MAX_QUEUED_MESSAGES as i64 - 1)))
        );

        // Draining frees capacity for subsequent sends.
        unsafe {
            set(&message, c"meter", 999);
        }
        assert_eq!(notify_off_thread(&proxy, message.as_ptr()), kResultOk);
        assert_eq!(proxy.deliver_queued(), 1);
        assert_eq!(
            destination.received().last(),
            Some(&("meter".to_string(), Some(999)))
        );
    }

    #[test]
    fn total_queued_payload_bytes_are_bounded() {
        let (proxy, destination) = proxy_with_destination();
        let msg = create_host_message().to_com_ptr::<IMessage>().unwrap();
        let chunk_len = 60 * 1024usize;
        let payload = vec![0xABu8; chunk_len];
        unsafe {
            msg.setMessageID(c"bin".as_ptr());
            ComRef::from_raw(msg.getAttributes()).unwrap().setBinary(
                c"blob".as_ptr(),
                payload.as_ptr().cast(),
                payload.len() as u32,
            );
        }

        let per_message_bytes = "bin".len() + "blob".len() + chunk_len;
        let expected_fit = MAX_QUEUED_MESSAGE_BYTES / per_message_bytes;
        assert!(expected_fit > 0 && expected_fit < MAX_QUEUED_MESSAGES);

        for _ in 0..expected_fit {
            assert_eq!(notify_off_thread(&proxy, msg.as_ptr()), kResultOk);
        }
        assert_eq!(notify_off_thread(&proxy, msg.as_ptr()), kResultFalse);
        assert_eq!(proxy.stats().dropped_full, 1);
        assert_eq!(proxy.pending_bytes(), expected_fit * per_message_bytes);

        assert_eq!(proxy.deliver_queued(), expected_fit);
        assert_eq!(proxy.pending_bytes(), 0);
        assert_eq!(destination.received().len(), expected_fit);
    }

    #[test]
    fn oversized_off_thread_messages_are_rejected_without_queuing() {
        let (proxy, destination) = proxy_with_destination();

        // 1. Binary payload larger than MAX_MESSAGE_SNAPSHOT_BYTES.
        let big_bin = create_host_message().to_com_ptr::<IMessage>().unwrap();
        let oversized = vec![1u8; MAX_MESSAGE_SNAPSHOT_BYTES + 1];
        unsafe {
            big_bin.setMessageID(c"big".as_ptr());
            ComRef::from_raw(big_bin.getAttributes())
                .unwrap()
                .setBinary(
                    c"b".as_ptr(),
                    oversized.as_ptr().cast(),
                    oversized.len() as u32,
                );
        }
        assert_eq!(notify_off_thread(&proxy, big_bin.as_ptr()), kResultFalse);

        // 2. Message ID longer than MAX_MESSAGE_ID_BYTES.
        let long_id = create_host_message().to_com_ptr::<IMessage>().unwrap();
        let id = std::ffi::CString::new(vec![b'a'; MAX_MESSAGE_ID_BYTES + 1]).unwrap();
        unsafe {
            long_id.setMessageID(id.as_ptr());
        }
        assert_eq!(notify_off_thread(&proxy, long_id.as_ptr()), kResultFalse);

        // 3. Attribute count greater than MAX_MESSAGE_ATTRIBUTES.
        let many_attrs = create_host_message().to_com_ptr::<IMessage>().unwrap();
        unsafe {
            many_attrs.setMessageID(c"many".as_ptr());
            let attrs = ComRef::from_raw(many_attrs.getAttributes()).unwrap();
            for i in 0..=MAX_MESSAGE_ATTRIBUTES {
                let key = std::ffi::CString::new(format!("k{i}")).unwrap();
                attrs.setInt(key.as_ptr(), i as i64);
            }
        }
        assert_eq!(notify_off_thread(&proxy, many_attrs.as_ptr()), kResultFalse);

        let stats = proxy.stats();
        assert_eq!(stats.dropped_oversized, 3);
        assert_eq!(stats.queued, 0);
        assert_eq!(proxy.pending_bytes(), 0);
        assert_eq!(proxy.deliver_queued(), 0);
        assert!(destination.received().is_empty());
    }

    #[test]
    fn mutation_after_off_thread_send_preserves_all_attribute_types() {
        #[derive(Debug, PartialEq)]
        struct CapturedMessage {
            id: String,
            int_val: i64,
            float_val: f64,
            str_val: String,
            bin_val: Vec<u8>,
        }
        #[derive(Default)]
        struct FullRecorder {
            captured: Mutex<Vec<CapturedMessage>>,
        }
        impl Class for FullRecorder {
            type Interfaces = (IConnectionPoint,);
        }
        impl IConnectionPointTrait for FullRecorder {
            unsafe fn connect(&self, _other: *mut IConnectionPoint) -> tresult {
                kResultOk
            }
            unsafe fn disconnect(&self, _other: *mut IConnectionPoint) -> tresult {
                kResultOk
            }
            unsafe fn notify(&self, message: *mut IMessage) -> tresult {
                let msg = ComRef::from_raw(message).unwrap();
                let id = CStr::from_ptr(msg.getMessageID())
                    .to_string_lossy()
                    .into_owned();
                let attrs = ComRef::from_raw(msg.getAttributes()).unwrap();
                let mut i = 0i64;
                let mut f = 0.0f64;
                let mut s = [0u16; 32];
                let mut bin_ptr: *const std::ffi::c_void = ptr::null();
                let mut bin_len = 0u32;
                assert_eq!(attrs.getInt(c"i".as_ptr(), &mut i), kResultOk);
                assert_eq!(attrs.getFloat(c"f".as_ptr(), &mut f), kResultOk);
                assert_eq!(
                    attrs.getString(
                        c"s".as_ptr(),
                        s.as_mut_ptr(),
                        std::mem::size_of_val(&s) as u32
                    ),
                    kResultOk
                );
                assert_eq!(
                    attrs.getBinary(c"b".as_ptr(), &mut bin_ptr, &mut bin_len),
                    kResultOk
                );
                let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
                let text = String::from_utf16_lossy(&s[..end]);
                let bin =
                    std::slice::from_raw_parts(bin_ptr as *const u8, bin_len as usize).to_vec();
                self.captured.lock().unwrap().push(CapturedMessage {
                    id,
                    int_val: i,
                    float_val: f,
                    str_val: text,
                    bin_val: bin,
                });
                kResultOk
            }
        }

        let dest = ComWrapper::new(FullRecorder::default());
        let proxy = ConnectionProxy::new(
            dest.to_com_ptr::<IConnectionPoint>().unwrap(),
            thread::current().id(),
            "test",
        );

        let msg = create_host_message().to_com_ptr::<IMessage>().unwrap();
        let first_str: Vec<u16> = "hello\0".encode_utf16().collect();
        let second_str: Vec<u16> = "mutated\0".encode_utf16().collect();
        let first_bin = [1u8, 2, 3, 4];
        let second_bin = [9u8, 8, 7];
        unsafe {
            msg.setMessageID(c"initial".as_ptr());
            let attrs = ComRef::from_raw(msg.getAttributes()).unwrap();
            attrs.setInt(c"i".as_ptr(), 42);
            attrs.setFloat(c"f".as_ptr(), 3.25);
            attrs.setString(c"s".as_ptr(), first_str.as_ptr());
            attrs.setBinary(
                c"b".as_ptr(),
                first_bin.as_ptr().cast(),
                first_bin.len() as u32,
            );
        }
        assert_eq!(notify_off_thread(&proxy, msg.as_ptr()), kResultOk);

        // Mutate every field and drop the message before the control thread pumps.
        unsafe {
            msg.setMessageID(c"changed".as_ptr());
            let attrs = ComRef::from_raw(msg.getAttributes()).unwrap();
            attrs.setInt(c"i".as_ptr(), -1);
            attrs.setFloat(c"f".as_ptr(), -9.5);
            attrs.setString(c"s".as_ptr(), second_str.as_ptr());
            attrs.setBinary(
                c"b".as_ptr(),
                second_bin.as_ptr().cast(),
                second_bin.len() as u32,
            );
        }
        drop(msg);

        assert_eq!(proxy.deliver_queued(), 1);
        let captured = dest.captured.lock().unwrap();
        assert_eq!(
            *captured,
            vec![CapturedMessage {
                id: "initial".to_string(),
                int_val: 42,
                float_val: 3.25,
                str_val: "hello".to_string(),
                bin_val: vec![1, 2, 3, 4],
            }]
        );
    }

    #[test]
    fn contended_message_locks_are_rejected_without_blocking() {
        let (proxy, destination) = proxy_with_destination();
        let wrapper = create_host_message();
        let ptr = wrapper.as_com_ref::<IMessage>().unwrap().as_ptr();

        // Contend on `id` lock.
        {
            let _id_guard = wrapper.data.id.lock().unwrap();
            assert_eq!(notify_off_thread(&proxy, ptr), kResultFalse);
        }
        // Contend on `attributes` lock.
        {
            let _attrs_guard = wrapper.data.attributes.attrs.lock().unwrap();
            assert_eq!(notify_off_thread(&proxy, ptr), kResultFalse);
        }

        let stats = proxy.stats();
        assert_eq!(stats.dropped_contended, 2);
        assert_eq!(stats.queued, 0);
        assert_eq!(proxy.deliver_queued(), 0);
        assert!(destination.received().is_empty());

        // Once contention clears, sending succeeds.
        assert_eq!(notify_off_thread(&proxy, ptr), kResultOk);
        assert_eq!(proxy.deliver_queued(), 1);
    }

    #[test]
    fn disconnect_during_delivery_stops_remaining_messages_without_deadlock() {
        struct DisconnectingEndpoint {
            pair: Mutex<Option<Arc<ConnectionPair>>>,
            received: Mutex<Vec<String>>,
        }
        impl Class for DisconnectingEndpoint {
            type Interfaces = (IConnectionPoint,);
        }
        impl IConnectionPointTrait for DisconnectingEndpoint {
            unsafe fn connect(&self, _other: *mut IConnectionPoint) -> tresult {
                kResultOk
            }
            unsafe fn disconnect(&self, _other: *mut IConnectionPoint) -> tresult {
                kResultOk
            }
            unsafe fn notify(&self, message: *mut IMessage) -> tresult {
                let msg = ComRef::from_raw(message).unwrap();
                let id = CStr::from_ptr(msg.getMessageID())
                    .to_string_lossy()
                    .into_owned();
                self.received.lock().unwrap().push(id);
                // Re-entrantly disconnect while the first message is being delivered.
                if let Some(pair) = self.pair.lock().unwrap().clone() {
                    pair.disconnect();
                }
                kResultOk
            }
        }

        struct CapturingPeer {
            connected: Mutex<Option<usize>>,
        }
        impl Class for CapturingPeer {
            type Interfaces = (IConnectionPoint,);
        }
        impl IConnectionPointTrait for CapturingPeer {
            unsafe fn connect(&self, other: *mut IConnectionPoint) -> tresult {
                *self.connected.lock().unwrap() = Some(other as usize);
                kResultOk
            }
            unsafe fn disconnect(&self, _other: *mut IConnectionPoint) -> tresult {
                *self.connected.lock().unwrap() = None;
                kResultOk
            }
            unsafe fn notify(&self, _message: *mut IMessage) -> tresult {
                kResultOk
            }
        }

        let comp = ComWrapper::new(CapturingPeer {
            connected: Mutex::new(None),
        });
        let ctrl = ComWrapper::new(DisconnectingEndpoint {
            pair: Mutex::new(None),
            received: Mutex::new(Vec::new()),
        });
        let pair = Arc::new(
            unsafe {
                ConnectionPair::connect(
                    comp.to_com_ptr::<IConnectionPoint>().unwrap(),
                    ctrl.to_com_ptr::<IConnectionPoint>().unwrap(),
                )
            }
            .expect("connect"),
        );
        *ctrl.pair.lock().unwrap() = Some(pair.clone());

        let proxy_ptr = comp.connected.lock().unwrap().expect("proxy connected");
        for (id, value) in [(c"first", 1), (c"second", 2), (c"third", 3)] {
            let msg = message(id, value);
            let msg_addr = msg.as_ptr() as usize;
            let res = thread::scope(|scope| {
                scope
                    .spawn(move || unsafe {
                        ComRef::<IConnectionPoint>::from_raw(proxy_ptr as *mut IConnectionPoint)
                            .unwrap()
                            .notify(msg_addr as *mut IMessage)
                    })
                    .join()
                    .unwrap()
            });
            assert_eq!(res, kResultOk);
        }

        assert_eq!(pair.deliver_queued(), 1);
        assert_eq!(*ctrl.received.lock().unwrap(), vec!["first".to_string()]);
        let stats = pair.stats();
        assert_eq!(stats.delivered, 1);
        assert_eq!(stats.discarded_on_close, 2);

        // Sending after disconnect is rejected as closed.
        let late = message(c"late", 4);
        let late_addr = late.as_ptr() as usize;
        let res = thread::scope(|scope| {
            scope
                .spawn(move || unsafe {
                    ComRef::<IConnectionPoint>::from_raw(proxy_ptr as *mut IConnectionPoint)
                        .unwrap()
                        .notify(late_addr as *mut IMessage)
                })
                .join()
                .unwrap()
        });
        assert_eq!(res, kResultFalse);
        assert_eq!(pair.stats().dropped_closed, 1);
        *ctrl.pair.lock().unwrap() = None;
    }

    #[test]
    fn steady_state_delivery_recycles_snapshot_buffers() {
        let (proxy, destination) = proxy_with_destination();
        proxy.reserve_off_thread_snapshots(2, 128);
        assert_eq!(proxy.spare.len(), 2);

        let msg = message(c"tick", 7);
        assert_eq!(notify_off_thread(&proxy, msg.as_ptr()), kResultOk);
        assert_eq!(proxy.spare.len(), 1);
        assert_eq!(proxy.deliver_queued(), 1);
        assert_eq!(proxy.spare.len(), 2);
        assert_eq!(destination.received().len(), 1);
    }

    /// `IAttributeList` cannot list its keys, so a message the host did not create cannot be
    /// copied. It is dropped, and the drop is countable. On the control thread it still
    /// forwards synchronously.
    #[test]
    fn an_off_thread_foreign_message_is_dropped_and_counted() {
        let (proxy, destination) = proxy_with_destination();
        let foreign = ComWrapper::new(ForeignMessage)
            .to_com_ptr::<IMessage>()
            .unwrap();

        assert_eq!(notify_off_thread(&proxy, foreign.as_ptr()), kResultFalse);
        assert_eq!(proxy.stats().dropped_unsupported, 1);
        assert_eq!(proxy.dropped_message_count(), 1);
        assert_eq!(proxy.deliver_queued(), 0);
        assert!(destination.received().is_empty());
    }

    #[test]
    fn on_thread_foreign_message_forwards_directly() {
        #[derive(Default)]
        struct IdRecorder {
            ids: Mutex<Vec<String>>,
        }
        impl Class for IdRecorder {
            type Interfaces = (IConnectionPoint,);
        }
        impl IConnectionPointTrait for IdRecorder {
            unsafe fn connect(&self, _other: *mut IConnectionPoint) -> tresult {
                kResultOk
            }
            unsafe fn disconnect(&self, _other: *mut IConnectionPoint) -> tresult {
                kResultOk
            }
            unsafe fn notify(&self, message: *mut IMessage) -> tresult {
                let id = CStr::from_ptr(ComRef::from_raw(message).unwrap().getMessageID())
                    .to_string_lossy()
                    .into_owned();
                self.ids.lock().unwrap().push(id);
                kResultOk
            }
        }
        let dest = ComWrapper::new(IdRecorder::default());
        let proxy = ConnectionProxy::new(
            dest.to_com_ptr::<IConnectionPoint>().unwrap(),
            thread::current().id(),
            "test",
        );
        let foreign = ComWrapper::new(ForeignMessage)
            .to_com_ptr::<IMessage>()
            .unwrap();
        assert_eq!(unsafe { proxy.notify(foreign.as_ptr()) }, kResultOk);
        assert_eq!(*dest.ids.lock().unwrap(), vec!["foreign".to_string()]);
        assert_eq!(proxy.dropped_message_count(), 0);
    }

    /// Endpoint stub that records connect/disconnect peers and optionally refuses `connect`.
    struct TrackingEndpoint {
        refuse_connect: AtomicBool,
        connected_peers: Mutex<Vec<usize>>,
        disconnected_peers: Mutex<Vec<usize>>,
        received_threads: Mutex<Vec<ThreadId>>,
    }

    impl TrackingEndpoint {
        fn new(refuse_connect: bool) -> Self {
            Self {
                refuse_connect: AtomicBool::new(refuse_connect),
                connected_peers: Mutex::new(Vec::new()),
                disconnected_peers: Mutex::new(Vec::new()),
                received_threads: Mutex::new(Vec::new()),
            }
        }
    }

    impl Class for TrackingEndpoint {
        type Interfaces = (IConnectionPoint,);
    }

    impl IConnectionPointTrait for TrackingEndpoint {
        unsafe fn connect(&self, other: *mut IConnectionPoint) -> tresult {
            if self.refuse_connect.load(Ordering::Acquire) {
                return kResultFalse;
            }
            self.connected_peers.lock().unwrap().push(other as usize);
            kResultOk
        }

        unsafe fn disconnect(&self, other: *mut IConnectionPoint) -> tresult {
            self.disconnected_peers.lock().unwrap().push(other as usize);
            kResultOk
        }

        unsafe fn notify(&self, _message: *mut IMessage) -> tresult {
            self.received_threads
                .lock()
                .unwrap()
                .push(thread::current().id());
            kResultOk
        }
    }

    #[test]
    fn proxy_policy_uses_host_proxies_and_disconnects_matching_pointers() {
        let comp = ComWrapper::new(TrackingEndpoint::new(false));
        let ctrl = ComWrapper::new(TrackingEndpoint::new(false));
        let comp_ptr = comp.to_com_ptr::<IConnectionPoint>().unwrap();
        let ctrl_ptr = ctrl.to_com_ptr::<IConnectionPoint>().unwrap();

        let pair = unsafe {
            ConnectionPair::connect_with_policy(
                comp_ptr.clone(),
                ctrl_ptr.clone(),
                ConnectionPolicy::Proxy,
            )
        }
        .expect("proxy connect");

        let comp_peer = comp.connected_peers.lock().unwrap()[0];
        let ctrl_peer = ctrl.connected_peers.lock().unwrap()[0];
        assert_ne!(comp_peer, ctrl_ptr.as_ptr() as usize);
        assert_ne!(ctrl_peer, comp_ptr.as_ptr() as usize);

        // Off-thread notify through component's peer queues for the control thread.
        let control_thread = thread::current().id();
        let msg = message(c"ping", 1);
        let msg_addr = msg.as_ptr() as usize;
        thread::scope(|scope| {
            scope
                .spawn(move || unsafe {
                    assert_eq!(
                        ComRef::<IConnectionPoint>::from_raw(comp_peer as *mut IConnectionPoint)
                            .unwrap()
                            .notify(msg_addr as *mut IMessage),
                        kResultOk
                    );
                })
                .join()
                .unwrap();
        });
        assert!(ctrl.received_threads.lock().unwrap().is_empty());
        assert_eq!(pair.deliver_queued(), 1);
        assert_eq!(*ctrl.received_threads.lock().unwrap(), vec![control_thread]);

        // Disconnect is idempotent and passes back the exact proxy pointers.
        unsafe {
            pair.disconnect();
            pair.disconnect();
        }
        drop(pair);
        assert_eq!(*comp.disconnected_peers.lock().unwrap(), vec![comp_peer]);
        assert_eq!(*ctrl.disconnected_peers.lock().unwrap(), vec![ctrl_peer]);
    }

    #[test]
    fn direct_policy_connects_endpoints_directly_without_rust_proxies() {
        let comp = ComWrapper::new(TrackingEndpoint::new(false));
        let ctrl = ComWrapper::new(TrackingEndpoint::new(false));
        let comp_ptr = comp.to_com_ptr::<IConnectionPoint>().unwrap();
        let ctrl_ptr = ctrl.to_com_ptr::<IConnectionPoint>().unwrap();

        let pair = unsafe {
            ConnectionPair::connect_with_policy(
                comp_ptr.clone(),
                ctrl_ptr.clone(),
                ConnectionPolicy::Direct,
            )
        }
        .expect("direct connect");

        // Neither endpoint receives a Rust ConnectionProxy — each receives its plugin peer.
        assert_eq!(
            *comp.connected_peers.lock().unwrap(),
            vec![ctrl_ptr.as_ptr() as usize]
        );
        assert_eq!(
            *ctrl.connected_peers.lock().unwrap(),
            vec![comp_ptr.as_ptr() as usize]
        );
        assert_eq!(pair.deliver_queued(), 0);
        assert_eq!(pair.dropped_message_count(), 0);
        assert_eq!(pair.stats(), ConnectionMessageStats::default());

        // Disconnect is idempotent and passes back the exact direct peer pointers.
        unsafe {
            pair.disconnect();
            pair.disconnect();
        }
        drop(pair);
        assert_eq!(
            *comp.disconnected_peers.lock().unwrap(),
            vec![ctrl_ptr.as_ptr() as usize]
        );
        assert_eq!(
            *ctrl.disconnected_peers.lock().unwrap(),
            vec![comp_ptr.as_ptr() as usize]
        );
    }

    #[test]
    fn both_policies_roll_back_component_connection_when_controller_refuses() {
        for policy in [ConnectionPolicy::Proxy, ConnectionPolicy::Direct] {
            let comp = ComWrapper::new(TrackingEndpoint::new(false));
            let ctrl = ComWrapper::new(TrackingEndpoint::new(true));
            let comp_ptr = comp.to_com_ptr::<IConnectionPoint>().unwrap();
            let ctrl_ptr = ctrl.to_com_ptr::<IConnectionPoint>().unwrap();

            let pair = unsafe {
                ConnectionPair::connect_with_policy(comp_ptr.clone(), ctrl_ptr.clone(), policy)
            };
            assert!(pair.is_none());
            let connected = comp.connected_peers.lock().unwrap().clone();
            assert_eq!(connected.len(), 1);
            assert_eq!(
                *comp.disconnected_peers.lock().unwrap(),
                connected,
                "rollback for {policy:?} must disconnect the exact peer connected earlier"
            );
            assert!(ctrl.disconnected_peers.lock().unwrap().is_empty());
        }
    }

    /// Only lost messages increment the counter: a forwarded or queued message and a malformed
    /// one must not inflate it.
    #[test]
    fn forwarded_queued_and_null_notifies_do_not_count_as_drops() {
        let (proxy, destination) = proxy_with_destination();
        let message = message(c"ok", 1);

        assert_eq!(unsafe { proxy.notify(message.as_ptr()) }, kResultOk);
        assert_eq!(notify_off_thread(&proxy, message.as_ptr()), kResultOk);
        assert_eq!(unsafe { proxy.notify(ptr::null_mut()) }, kResultFalse);

        assert_eq!(proxy.deliver_queued(), 1);
        assert_eq!(destination.received().len(), 2);
        assert_eq!(proxy.dropped_message_count(), 0);
    }

    #[test]
    fn host_message_exposes_internal_interface_while_foreign_message_does_not() {
        let host = create_host_message().to_com_ptr::<IMessage>().unwrap();
        assert!(host.cast::<IHostMessageInternal>().is_some());

        let foreign = ComWrapper::new(ForeignMessage)
            .to_com_ptr::<IMessage>()
            .unwrap();
        assert!(foreign.cast::<IHostMessageInternal>().is_none());
    }
}

#[cfg(test)]
mod host_event_list_tests {
    use super::*;

    /// The address of every reserved buffer, smallest capacity first: a buffer that comes
    /// back to the reserve is the same allocation, never a fresh one.
    fn spare_addresses(list: &HostEventList) -> Vec<(usize, usize)> {
        let mut spare: Vec<(usize, usize)> = list
            .spare_payloads
            .lock()
            .unwrap()
            .spare
            .iter()
            .map(|buffer| (buffer.capacity(), buffer.as_ptr() as usize))
            .collect();
        spare.sort();
        spare
    }

    fn queued_data(list: &HostEventList) -> Vec<(i32, Vec<u8>, usize)> {
        list.events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| match &event.data {
                PluginEventData::Data { bytes, .. } => {
                    Some((event.sample_offset, bytes.clone(), bytes.as_ptr() as usize))
                }
                _ => None,
            })
            .collect()
    }

    /// A host queuing SysEx from the audio thread copies it into a reserved buffer, and the
    /// buffer returns to the reserve when the block's events are cleared, rather than being
    /// freed there.
    #[test]
    fn a_sysex_copy_rides_a_reserved_buffer_and_returns_to_it() {
        let list = HostEventList::new();
        list.reserve_payloads(2, 16);
        list.reserve_payloads(1, 256);
        let reserved = spare_addresses(&list);

        let short = [0xf0, 0x7e, 0x00, 0x06, 0x01, 0xf7];
        let long = [0xf0; 100];
        assert!(list.add_data_from_slice(0, 3, 0, &short));
        assert!(list.add_data_from_slice(0, 9, 0, &long));
        let queued = queued_data(&list);
        assert_eq!(queued[0].0, 3);
        assert_eq!(queued[0].1, short);
        assert_eq!(queued[1].1, long);
        // The short message took a 16-byte buffer, leaving the 256-byte one for the long.
        let addresses: Vec<usize> = reserved.iter().map(|&(_, a)| a).collect();
        assert!(addresses[..2].contains(&queued[0].2));
        assert_eq!(queued[1].2, addresses[2]);
        assert_eq!(spare_addresses(&list).len(), 1);

        list.clear();
        assert_eq!(spare_addresses(&list), reserved);
    }

    /// With no reserved buffer free that fits, the slice path queues nothing rather than
    /// allocate one.
    #[test]
    fn a_sysex_copy_with_no_free_buffer_that_fits_is_refused() {
        let list = HostEventList::new();
        assert!(!list.add_data_from_slice(0, 0, 0, &[0xf0, 0xf7]));
        list.reserve_payloads(1, 4);
        assert!(!list.add_data_from_slice(0, 0, 0, &[0xf0, 1, 2, 3, 0xf7]));
        assert!(list.add_data_from_slice(0, 0, 0, &[0xf0, 1, 0xf7]));
        assert!(!list.add_data_from_slice(0, 0, 0, &[0xf0, 0xf7]));
        assert_eq!(queued_data(&list).len(), 1);
    }

    /// An event the list refuses, or one a chunk's staging drops past the cap, gives its
    /// buffer back to the reserve too.
    #[test]
    fn a_refused_sysex_copy_returns_its_buffer() {
        let list = HostEventList::new();
        list.reserve_payloads(2, 8);
        let reserved = spare_addresses(&list);
        let event: Event = unsafe { std::mem::zeroed() };
        for _ in 0..MAX_QUEUED_EVENTS {
            list.add_raw_event(&event);
        }
        assert!(!list.add_data_from_slice(0, 0, 0, &[0xf0, 0xf7]));
        assert_eq!(spare_addresses(&list), reserved);

        list.clear();
        assert!(list.add_data_from_slice(0, 0, 0, &[0xf0, 0xf7]));
        let mut staged = Vec::new();
        list.drain_each(|event| staged.push(event));
        let mut over_cap = Vec::with_capacity(MAX_QUEUED_EVENTS + 1);
        over_cap.extend((0..MAX_QUEUED_EVENTS).map(|_| {
            PluginEvent::from(crate::midi::MidiEvent::NoteOn {
                channel: crate::midi::MidiChannel::Ch1,
                note: 60,
                velocity: 100,
            })
        }));
        over_cap.extend(staged);
        list.reset_with(over_cap);
        assert_eq!(spare_addresses(&list), reserved);

        // Staging replaces whatever the list held.
        list.clear();
        assert!(list.add_data_from_slice(0, 0, 0, &[0xf0, 0xf7]));
        list.reset_with(std::iter::empty());
        assert_eq!(spare_addresses(&list), reserved);

        // Over the payload budget, whether queued one at a time or staged.
        let a_megabyte = || PluginEvent::sysex(vec![0xf0; MAX_QUEUED_EVENT_PAYLOAD_BYTES / 8]);
        for _ in 0..8 {
            assert!(list.add_event(a_megabyte()));
        }
        assert!(!list.add_data_from_slice(0, 0, 0, &[0xf0, 0xf7]));
        assert_eq!(spare_addresses(&list), reserved);
        let mut staged = Vec::new();
        list.drain_each(|event| staged.push(event));
        assert!(list.add_data_from_slice(0, 0, 0, &[0xf0, 0xf7]));
        let reserved_event = list.events.lock().unwrap().pop().unwrap();
        list.reset_with(staged.into_iter().chain([reserved_event]));
        assert_eq!(spare_addresses(&list), reserved);
    }

    /// `send_sysex` allocates its own buffer, and that buffer must not take the slot a
    /// reserved buffer comes back to. Here the ordinary message leaves the list ahead of the
    /// reserved one; if it took the slot, the reserved buffer would be freed and every later
    /// 128-byte message would be refused despite the reservation.
    #[test]
    fn an_ordinary_sysex_never_takes_a_reserved_buffers_slot() {
        let list = HostEventList::new();
        list.reserve_payloads(1, 256);
        let reserved = spare_addresses(&list);

        assert!(list.add_event(PluginEvent::sysex(vec![0xf0, 0xf7])));
        assert!(list.add_data_from_slice(0, 0, 0, &[0xf0; 128]));
        list.clear();

        assert_eq!(spare_addresses(&list), reserved);
        assert!(
            list.add_data_from_slice(0, 0, 0, &[0xf0; 128]),
            "the ordinary message evicted the reserved buffer"
        );
        list.clear();
        assert_eq!(spare_addresses(&list), reserved);
    }

    /// Reservations add up, counting the buffers queued at the time: a later reservation
    /// sized against only the buffers that happen to be free would leave the queued one with
    /// no slot to come back to, and it would be freed on the audio thread.
    #[test]
    fn a_later_reservation_keeps_a_slot_for_a_buffer_already_queued() {
        let list = HostEventList::new();
        list.reserve_payloads(1, 8);
        let small = spare_addresses(&list)[0];
        assert!(list.add_data_from_slice(0, 0, 0, &[0xf0, 1, 2, 3, 4, 5, 6, 0xf7]));
        list.reserve_payloads(1, 256);
        let large = spare_addresses(&list)[0];
        assert!(list.add_data_from_slice(0, 0, 0, &[0xf0; 128]));
        list.clear();

        assert_eq!(spare_addresses(&list), vec![small, large]);
        assert!(list.add_data_from_slice(0, 0, 0, &[0xf0; 128]));
        assert!(list.add_data_from_slice(0, 0, 0, &[0xf0, 0xf7]));
    }

    #[allow(clippy::unnecessary_cast)] // the constant is i32 on Windows and u32 elsewhere
    const MIDI_SYSEX: u32 = DataEvent_::DataTypes_::kMidiSysEx as u32;

    /// `process()` is the input list's only drain and it returns early while the plugin isn't
    /// processing, so queueing MIDI at a stopped plugin must not grow the list forever.
    #[test]
    fn queued_events_are_capped_so_a_stopped_plugin_cannot_grow_them() {
        let list = HostEventList::new();
        let event: Event = unsafe { std::mem::zeroed() };

        for _ in 0..(MAX_QUEUED_EVENTS + 500) {
            list.add_raw_event(&event);
        }
        assert_eq!(unsafe { list.getEventCount() }, MAX_QUEUED_EVENTS as i32);

        // The plugin-facing COM path is capped too, and reports the refusal.
        let mut event = event;
        assert_eq!(
            unsafe { list.addEvent(&mut event as *mut Event) },
            kResultFalse
        );

        // Clearing (as each block does) makes room again without dropping capacity.
        list.clear();
        assert_eq!(unsafe { list.getEventCount() }, 0);
        assert!(list.events.lock().unwrap().capacity() >= MAX_QUEUED_EVENTS);
        list.add_raw_event(&event);
        assert_eq!(unsafe { list.getEventCount() }, 1);
    }

    #[test]
    fn sysex_is_deep_copied_before_plugin_memory_expires() {
        let list = HostEventList::new();
        let source = vec![0xf0, 0x7d, 1, 2, 3, 0xf7];
        let source_ptr = source.as_ptr();
        let mut raw: Event = unsafe { std::mem::zeroed() };
        raw.r#type = Event_::EventTypes_::kDataEvent as u16;
        raw.__field0.data = DataEvent {
            size: source.len() as u32,
            r#type: MIDI_SYSEX,
            bytes: source_ptr,
        };

        assert_eq!(unsafe { list.addEvent(&mut raw) }, kResultOk);
        drop(source);

        let stored = list.events.lock().unwrap();
        let PluginEventData::Data { bytes, .. } = &stored[0].data else {
            panic!("expected data event");
        };
        assert_eq!(bytes, &[0xf0, 0x7d, 1, 2, 3, 0xf7]);
        assert_ne!(bytes.as_ptr(), source_ptr);
        drop(stored);

        let mut returned: Event = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { list.getEvent(0, &mut returned) }, kResultOk);
        let returned_data = unsafe { returned.__field0.data };
        assert_eq!(
            unsafe { std::slice::from_raw_parts(returned_data.bytes, returned_data.size as usize) },
            &[0xf0, 0x7d, 1, 2, 3, 0xf7]
        );
    }

    #[test]
    fn malformed_or_oversized_pointer_payloads_are_rejected() {
        let list = HostEventList::new();
        let mut raw: Event = unsafe { std::mem::zeroed() };
        raw.r#type = Event_::EventTypes_::kDataEvent as u16;
        raw.__field0.data = DataEvent {
            size: 1,
            r#type: MIDI_SYSEX,
            bytes: ptr::null(),
        };
        assert_eq!(unsafe { list.addEvent(&mut raw) }, kResultFalse);

        raw.__field0.data.size = (MAX_EVENT_PAYLOAD_BYTES + 1) as u32;
        raw.__field0.data.bytes = std::ptr::dangling();
        assert_eq!(unsafe { list.addEvent(&mut raw) }, kResultFalse);
        assert_eq!(unsafe { list.getEventCount() }, 0);
    }
}

#[cfg(test)]
mod plug_frame_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicUsize, Ordering};

    struct FakePlugView {
        on_size_calls: Arc<AtomicUsize>,
        on_size_result: Arc<AtomicI32>,
        observed_unlocked_slot: Arc<AtomicBool>,
        slot: Arc<Mutex<Option<(i32, i32)>>>,
        reenter_once: AtomicBool,
        frame: AtomicPtr<IPlugFrame>,
        view: Arc<AtomicPtr<IPlugView>>,
    }

    impl Class for FakePlugView {
        type Interfaces = (IPlugView,);
    }

    impl IPlugViewTrait for FakePlugView {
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

        unsafe fn onKeyDown(&self, _key: char16, _key_code: int16, _modifiers: int16) -> tresult {
            kResultOk
        }

        unsafe fn onKeyUp(&self, _key: char16, _key_code: int16, _modifiers: int16) -> tresult {
            kResultOk
        }

        unsafe fn getSize(&self, _size: *mut ViewRect) -> tresult {
            kResultOk
        }

        unsafe fn onSize(&self, _new_size: *mut ViewRect) -> tresult {
            self.on_size_calls.fetch_add(1, Ordering::SeqCst);
            self.observed_unlocked_slot
                .store(self.slot.try_lock().is_ok(), Ordering::SeqCst);

            if self.reenter_once.swap(false, Ordering::SeqCst) {
                let frame = ComRef::<IPlugFrame>::from_raw(self.frame.load(Ordering::SeqCst))
                    .expect("frame pointer");
                let mut nested = ViewRect {
                    left: 0,
                    top: 0,
                    right: 321,
                    bottom: 123,
                };
                assert_eq!(
                    frame.resizeView(self.view.load(Ordering::SeqCst), &mut nested),
                    kResultOk
                );
            }
            self.on_size_result.load(Ordering::SeqCst)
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

    #[cfg(target_os = "linux")]
    fn make_frame(slot: Arc<Mutex<Option<(i32, i32)>>>) -> HostPlugFrame {
        HostPlugFrame::new(slot, Arc::new(Mutex::new(RunLoopRegistry::new())))
    }

    #[cfg(not(target_os = "linux"))]
    fn make_frame(slot: Arc<Mutex<Option<(i32, i32)>>>) -> HostPlugFrame {
        HostPlugFrame::new(slot)
    }

    #[test]
    fn records_requested_size_and_calls_on_size_synchronously() {
        let slot = Arc::new(Mutex::new(None));
        let frame = make_frame(slot.clone());
        let calls = Arc::new(AtomicUsize::new(0));
        let unlocked = Arc::new(AtomicBool::new(false));
        let view = ComWrapper::new(FakePlugView {
            on_size_calls: calls.clone(),
            on_size_result: Arc::new(AtomicI32::new(kResultOk)),
            observed_unlocked_slot: unlocked.clone(),
            slot: slot.clone(),
            reenter_once: AtomicBool::new(false),
            frame: AtomicPtr::new(std::ptr::null_mut()),
            view: Arc::new(AtomicPtr::new(std::ptr::null_mut())),
        });
        let view = view.to_com_ptr::<IPlugView>().unwrap();
        let mut rect = ViewRect {
            left: 0,
            top: 0,
            right: 640,
            bottom: 480,
        };
        let r = unsafe { frame.resizeView(view.as_ptr(), &mut rect) };
        assert_eq!(r, kResultOk);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(unlocked.load(Ordering::SeqCst));
        assert_eq!(*slot.lock().unwrap(), Some((640, 480)));
    }

    #[test]
    fn rejects_nulls_and_invalid_dimensions_without_recording() {
        let slot = Arc::new(Mutex::new(None));
        let frame = make_frame(slot.clone());
        let mut rect = ViewRect {
            left: 5,
            top: 5,
            right: 5,
            bottom: 10,
        };
        assert_eq!(
            unsafe { frame.resizeView(std::ptr::null_mut(), &mut rect) },
            kInvalidArgument
        );
        assert_eq!(
            unsafe { frame.resizeView(std::ptr::null_mut(), std::ptr::null_mut()) },
            kInvalidArgument
        );
        assert_eq!(*slot.lock().unwrap(), None);
    }

    #[test]
    fn propagates_on_size_failure_and_allows_reentrant_resize() {
        let slot = Arc::new(Mutex::new(None));
        let frame = make_frame(slot.clone());
        let frame_wrapper = {
            #[cfg(target_os = "linux")]
            {
                ComWrapper::new(HostPlugFrame::new(
                    slot.clone(),
                    Arc::new(Mutex::new(RunLoopRegistry::new())),
                ))
            }
            #[cfg(not(target_os = "linux"))]
            {
                ComWrapper::new(HostPlugFrame::new(slot.clone()))
            }
        };
        let frame_ptr = frame_wrapper.to_com_ptr::<IPlugFrame>().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let on_size_result = Arc::new(AtomicI32::new(kResultOk));
        let view_ptr = Arc::new(AtomicPtr::new(std::ptr::null_mut()));
        let view_wrapper = ComWrapper::new(FakePlugView {
            on_size_calls: calls.clone(),
            on_size_result: on_size_result.clone(),
            observed_unlocked_slot: Arc::new(AtomicBool::new(false)),
            slot: slot.clone(),
            reenter_once: AtomicBool::new(true),
            frame: AtomicPtr::new(frame_ptr.as_ptr()),
            view: view_ptr.clone(),
        });
        let view = view_wrapper.to_com_ptr::<IPlugView>().unwrap();
        view_ptr.store(view.as_ptr(), Ordering::SeqCst);

        let mut rect = ViewRect {
            left: 0,
            top: 0,
            right: 640,
            bottom: 480,
        };
        assert_eq!(
            unsafe { frame_ptr.resizeView(view.as_ptr(), &mut rect) },
            kResultOk
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(*slot.lock().unwrap(), Some((321, 123)));

        on_size_result.store(kResultFalse, Ordering::SeqCst);
        assert_eq!(
            unsafe { frame.resizeView(view.as_ptr(), &mut rect) },
            kResultFalse
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn run_loop_rejects_null_registrations_and_starts_empty() {
        use vst3::Steinberg::Linux::IRunLoopTrait;
        let reg = Arc::new(Mutex::new(RunLoopRegistry::new()));
        let frame = HostPlugFrame::new(Arc::new(Mutex::new(None)), reg.clone());
        // A registry with no editor attached is empty.
        assert!(reg.lock().unwrap().handlers.is_empty());
        assert!(reg.lock().unwrap().timers.is_empty());
        // Null handlers are rejected without touching the registry.
        unsafe {
            assert_eq!(
                frame.registerEventHandler(std::ptr::null_mut(), 3),
                kInvalidArgument
            );
            assert_eq!(
                frame.registerTimer(std::ptr::null_mut(), 16),
                kInvalidArgument
            );
        }
        assert!(reg.lock().unwrap().handlers.is_empty());
        assert!(reg.lock().unwrap().timers.is_empty());
    }
}

#[cfg(test)]
mod parameter_changes_tests {
    use super::*;

    #[test]
    fn enqueue_groups_by_id_orders_by_offset_and_clears() {
        let pc = ParameterChanges::default();
        pc.enqueue(7, 64, 0.9);
        pc.enqueue(7, 0, 0.5); // earlier offset, same id → must sort before the 64 point
        pc.enqueue(3, 0, 0.1);

        // Two distinct parameter ids → two queues; the processor reads this count.
        assert_eq!(unsafe { pc.getParameterCount() }, 2);
        {
            let queues = pc.queues.lock().unwrap();
            let q7 = queues.iter().find(|q| q.param_id() == 7).unwrap();
            assert_eq!(*q7.points.lock().unwrap(), vec![(0, 0.5), (64, 0.9)]);
            let q3 = queues.iter().find(|q| q.param_id() == 3).unwrap();
            assert_eq!(*q3.points.lock().unwrap(), vec![(0, 0.1)]);
        }

        // After a block the host clears it so values don't re-stick.
        pc.clear_all();
        assert_eq!(unsafe { pc.getParameterCount() }, 0);
    }

    #[test]
    fn active_points_can_be_drained_into_bounded_feedback_before_clear() {
        let pc = ParameterChanges::default();
        pc.enqueue(9, 31, 0.75);
        pc.enqueue(9, 2, 0.25);
        pc.enqueue(4, 0, 1.0);
        let mut seen = Vec::new();
        pc.for_each_active_point(|id, offset, value| seen.push((id, offset, value)));
        assert_eq!(seen, vec![(9, 2, 0.25), (9, 31, 0.75), (4, 0, 1.0)]);
        pc.clear_all();
        let mut after_clear = Vec::new();
        pc.for_each_active_point(|id, offset, value| after_clear.push((id, offset, value)));
        assert!(after_clear.is_empty());
    }

    /// Regression test for the plugin-facing `addParameterData`/`addPoint` path used for
    /// `ProcessData::outputParameterChanges`. Per the VST3 docs, `outputParameterChanges`
    /// describes changes for the *current* processing block only, mirroring the reference
    /// `ParameterChanges` host helper's `clearQueue()`. Without calling `clear_all()` before
    /// each block (as `PluginImpl::process` now does), a plugin emitting output parameter
    /// points for the same id every block would keep finding its own queue "already active"
    /// (since `used` never resets) and keep appending points to it forever.
    #[test]
    fn output_queue_is_isolated_per_block_and_does_not_grow_when_cleared() {
        let pc = ParameterChanges::default();

        // Simulate a plugin emitting one output point per block via the same `addParameterData`
        // activation path the real COM `IParameterChanges::addParameterData` call uses, then
        // insert the point directly into the returned slot's queue (equivalent to what the
        // plugin's `IParamValueQueue::addPoint` COM call would do on that same object).
        let emit_one_point = |pc: &ParameterChanges, id: u32, offset: i32, value: f64| {
            let mut index: i32 = -1;
            let queue_ptr =
                unsafe { pc.addParameterData(&id as *const u32, &mut index as *mut i32) };
            assert!(!queue_ptr.is_null());
            assert!(index >= 0);
            let queues = pc.queues.lock().unwrap();
            queues[index as usize].insert_point(offset, value);
        };

        // Block 1: plugin writes one point for parameter 42.
        emit_one_point(&pc, 42, 0, 0.1);
        assert_eq!(unsafe { pc.getParameterCount() }, 1);
        {
            let queues = pc.queues.lock().unwrap();
            let q = queues.iter().find(|q| q.param_id() == 42).unwrap();
            assert_eq!(*q.points.lock().unwrap(), vec![(0, 0.1)]);
        }
        let pool_len_after_block_1 = pc.queues.lock().unwrap().len();

        // Host resets the queue for the next block, as `PluginImpl::process` now does
        // immediately before invoking the processor.
        pc.clear_all();
        assert_eq!(unsafe { pc.getParameterCount() }, 0);

        // Block 2: plugin writes a different point for the same parameter id.
        emit_one_point(&pc, 42, 5, 0.9);
        assert_eq!(
            unsafe { pc.getParameterCount() },
            1,
            "clearing between blocks must not leave stale points visible or double-counted"
        );
        {
            let queues = pc.queues.lock().unwrap();
            let q = queues.iter().find(|q| q.param_id() == 42).unwrap();
            assert_eq!(
                *q.points.lock().unwrap(),
                vec![(5, 0.9)],
                "block 2 must only expose its own point, not block 1's stale value"
            );
        }

        // The pool is reused (recycled), not grown, across blocks.
        assert_eq!(
            pc.queues.lock().unwrap().len(),
            pool_len_after_block_1,
            "clearing between blocks must reuse pooled queues rather than growing the pool"
        );
    }

    /// A bounded pool hands out only the queues and points it was given, refuses a parameter or
    /// a point past them and counts each refusal, and never grows.
    #[test]
    fn a_bounded_output_pool_refuses_and_counts_rather_than_growing() {
        let pc = ParameterChanges::default();
        pc.reserve_bounded(2, 2);
        let add = |id: u32| unsafe { pc.addParameterData(&id, ptr::null_mut()) };
        let point = |q: *mut IParamValueQueue, offset: i32| unsafe {
            ComRef::from_raw(q)
                .unwrap()
                .addPoint(offset, 0.5, ptr::null_mut())
        };
        for _ in 0..2 {
            let (a, b) = (add(1), add(2));
            assert!(!a.is_null() && !b.is_null());
            assert_eq!(add(1), a, "a parameter named twice keeps its queue");
            assert!(add(3).is_null(), "a third parameter is past the pool");
            assert_eq!(point(a, 0), kResultOk);
            assert_eq!(point(a, 1), kResultOk);
            assert_eq!(point(a, 2), kResultFalse, "a third point is past the queue");
            assert_eq!(unsafe { pc.getParameterCount() }, 2);
            pc.clear_all();
        }
        assert_eq!(pc.refused(), 4);
        assert_eq!(pc.queues.lock().unwrap().len(), 2, "the pool never grew");
        assert!(pc
            .queues
            .lock()
            .unwrap()
            .iter()
            .all(|q| q.points.lock().unwrap().capacity() == 2));
    }

    #[test]
    fn enqueue_with_nan_value_orders_by_offset_without_panicking() {
        // The queue is ordered by `sample_offset` (an i32 — total order), never by the f64
        // value, so a NaN value can never reach a comparator and can never panic or corrupt
        // ordering. This pins that property: the points sort by offset and the NaN survives
        // verbatim in its offset slot.
        let pc = ParameterChanges::default();
        pc.enqueue(1, 128, f64::NAN);
        pc.enqueue(1, 0, 0.25);
        pc.enqueue(1, 64, f64::NAN);

        let queues = pc.queues.lock().unwrap();
        let q = queues.iter().find(|q| q.param_id() == 1).unwrap();
        let points = q.points.lock().unwrap();
        let offsets: Vec<i32> = points.iter().map(|(off, _)| *off).collect();
        assert_eq!(offsets, vec![0, 64, 128]);
        // The finite point is intact and the two NaN-valued points are still NaN.
        assert_eq!(points[0].1, 0.25);
        assert!(points[1].1.is_nan());
        assert!(points[2].1.is_nan());
    }

    #[test]
    fn repeated_offsets_coalesce_in_place_and_bounded_enqueue_enforces_limits() {
        let pc = ParameterChanges::default();
        pc.reserve_bounded(2, 3);

        // Repeated writes at the same offset coalesce without consuming extra point slots.
        assert!(pc.enqueue(10, 0, 0.1));
        assert!(pc.enqueue(10, 0, 0.2));
        assert!(pc.enqueue(10, 16, 0.4));
        assert!(pc.enqueue(10, 16, 0.5));
        assert!(pc.enqueue(10, 8, 0.3));
        assert!(pc.enqueue(10, 8, 0.35));
        assert_eq!(pc.refused(), 0);

        // Fourth distinct offset is past the per-queue point bound of 3 and is refused.
        assert!(!pc.enqueue(10, 32, 0.9));
        assert_eq!(pc.refused(), 1);

        // Updating an already-present offset still succeeds even at full point capacity.
        assert!(pc.enqueue(10, 16, 0.6));
        assert_eq!(pc.refused(), 1);

        // Second parameter fits; third parameter is refused by the queue pool bound of 2.
        assert!(pc.enqueue(20, 0, 0.75));
        assert!(!pc.enqueue(30, 0, 0.5));
        assert_eq!(pc.refused(), 2);

        let mut points = Vec::new();
        pc.for_each_active_point(|id, offset, value| points.push((id, offset, value)));
        assert_eq!(
            points,
            vec![(10, 0, 0.2), (10, 8, 0.35), (10, 16, 0.6), (20, 0, 0.75)]
        );
    }
}

#[cfg(test)]
mod stream_state_type_tests {
    use super::*;

    /// Read one of `vst3`'s `CString` constants (a NUL-terminated `*const c_char`).
    fn sdk_constant(value: *const std::os::raw::c_char) -> &'static str {
        // SAFETY: the argument is a `'static` NUL-terminated literal generated by `vst3`.
        unsafe { CStr::from_ptr(value) }
            .to_str()
            .expect("SDK state-type constants are ASCII")
    }

    #[test]
    fn state_type_values_match_the_sdk_constants() {
        use vst3::Steinberg::Vst::StateType;

        assert_eq!(
            StreamStateType::Project.attribute_value(),
            sdk_constant(StateType::kProject),
        );
        assert_eq!(
            StreamStateType::TrackPreset.attribute_value(),
            sdk_constant(StateType::kTrackPreset),
        );
        // The one defined value this host does not produce; asserted so that adding it later
        // starts from the SDK spelling rather than a guess.
        assert_eq!(sdk_constant(StateType::kDefault), "Default");
    }

    #[test]
    fn the_attribute_is_published_under_the_sdk_key() {
        assert_eq!(sdk_constant(PresetAttributes::kStateType), "StateType");
        assert_eq!(
            sdk_constant(PresetAttributes::kFilePathStringType),
            "FilePathString"
        );
    }

    /// A project restore and a preset load must not look alike to the plugin: `kProject` is
    /// "restored from a project loading", and everything else is what the SDK's
    /// `Helpers::isProjectState` reports as "coming from a preset".
    #[test]
    fn a_state_context_picks_the_matching_state_type() {
        assert_eq!(
            StreamStateType::from(&StateContext::Project),
            StreamStateType::Project
        );
        assert_eq!(
            StreamStateType::from(&StateContext::preset()),
            StreamStateType::TrackPreset
        );
        assert_eq!(
            StreamStateType::from(&StateContext::preset_from_path("/tmp/Lead.vstpreset")),
            StreamStateType::TrackPreset
        );
    }
}

#[cfg(test)]
mod memory_stream_tests {
    use super::*;

    #[test]
    fn write_then_read_round_trips_from_start() {
        let s = MemoryStream::new(Vec::new());
        assert_eq!(s.write_at_cursor(&[1, 2, 3, 4]), Some(4));
        assert_eq!(s.position(), 4);
        assert_eq!(s.to_vec(), vec![1, 2, 3, 4]);

        // Rewind (mode 0 = SEEK_SET) and read it all back.
        assert_eq!(s.seek_to(0, 0), Some(0));
        assert_eq!(s.read_at_cursor(4), vec![1, 2, 3, 4]);
    }

    #[test]
    fn read_past_end_is_clamped() {
        let s = MemoryStream::new(vec![9, 8]);
        assert_eq!(s.read_at_cursor(10), vec![9, 8]);
        // Cursor now at end; further reads yield nothing.
        assert_eq!(s.read_at_cursor(10), Vec::<u8>::new());
    }

    #[test]
    fn seek_modes_and_overwrite() {
        let s = MemoryStream::new(vec![0, 0, 0, 0]);
        // SEEK_END then write appends.
        assert_eq!(s.seek_to(0, SEEK_END), Some(4));
        s.write_at_cursor(&[5]);
        assert_eq!(s.to_vec(), vec![0, 0, 0, 0, 5]);
        // SEEK_SET to 1 then overwrite in place.
        assert_eq!(s.seek_to(1, 0), Some(1));
        s.write_at_cursor(&[7, 7]);
        assert_eq!(s.to_vec(), vec![0, 7, 7, 0, 5]);
        // SEEK_CUR is relative, and a seek before the start clamps to it.
        assert_eq!(s.seek_to(-3, SEEK_CUR), Some(0));
        assert_eq!(s.seek_to(-100, SEEK_CUR), Some(0));
    }

    /// The cursor and the write length both come from the plugin, and the buffer grows to
    /// `cursor + length`. A wild seek followed by any write must not turn into a multi-gigabyte
    /// allocation — that panics on capacity overflow inside a vtable thunk, which aborts the
    /// process instead of unwinding.
    #[test]
    fn huge_seek_then_write_is_refused_instead_of_allocating() {
        let s = MemoryStream::new(Vec::new());

        // Past the cap: the seek itself is refused, so the cursor never gets there.
        assert_eq!(s.seek_to(i64::MAX / 2, 0), None);
        assert_eq!(s.position(), 0);
        assert_eq!(s.seek_to(MAX_STREAM_BYTES as i64 + 1, 0), None);
        assert_eq!(s.position(), 0);

        // At the cap the seek is allowed, but the write that would grow past it is not, and
        // the stream is left untouched.
        assert_eq!(
            s.seek_to(MAX_STREAM_BYTES as i64, 0),
            Some(MAX_STREAM_BYTES as i64)
        );
        assert_eq!(s.write_at_cursor(&[1]), None);
        assert!(s.to_vec().is_empty());
    }

    /// The same refusal through the COM vtable, which is where a real plugin arrives: a result
    /// code and a zero byte count, never a panic.
    #[test]
    fn com_write_past_the_cap_reports_an_error_code() {
        let s = MemoryStream::new(Vec::new());
        let mut byte = 0u8;
        let mut written: i32 = -1;

        unsafe {
            // A seek beyond the cap is rejected outright...
            let mut pos: i64 = -1;
            assert_eq!(
                s.seek(MAX_STREAM_BYTES as i64 * 4, 0, &mut pos),
                kInvalidArgument
            );

            // ...and a write from a legal cursor that would cross it fails cleanly.
            assert_eq!(s.seek(MAX_STREAM_BYTES as i64, 0, &mut pos), kResultOk);
            assert_eq!(pos, MAX_STREAM_BYTES as i64);
            let result = s.write(
                &mut byte as *mut u8 as *mut std::ffi::c_void,
                1,
                &mut written,
            );
            assert_eq!(result, kOutOfMemory);
            assert_eq!(written, 0);
        }
        assert!(s.to_vec().is_empty());
    }

    /// Growth is bounded like every other host-side buffer: a plugin that keeps writing hits
    /// the cap and is told so, rather than growing the host's memory without limit.
    #[test]
    fn total_size_is_capped() {
        let s = MemoryStream::new(Vec::new());
        // Land one byte short of the cap, then write two.
        assert_eq!(
            s.seek_to(MAX_STREAM_BYTES as i64 - 1, 0),
            Some(MAX_STREAM_BYTES as i64 - 1)
        );
        assert_eq!(s.write_at_cursor(&[1]), Some(1));
        assert_eq!(s.to_vec().len(), MAX_STREAM_BYTES);
        assert_eq!(s.write_at_cursor(&[2]), None);
        assert_eq!(s.to_vec().len(), MAX_STREAM_BYTES);
    }

    /// Read a UTF-16 attribute back the way a plugin would, or `None` when the stream does
    /// not carry it.
    fn read_attribute(stream: &MemoryStream, key: &CStr) -> Option<String> {
        unsafe {
            let attributes = ComRef::<IAttributeList>::from_raw(stream.getAttributes())
                .expect("MemoryStream must vend its owned attribute list");
            let mut buf = [0u16; 512];
            if attributes.getString(
                key.as_ptr(),
                buf.as_mut_ptr(),
                std::mem::size_of_val(&buf) as u32,
            ) != kResultOk
            {
                return None;
            }
            let end = buf.iter().position(|unit| *unit == 0).unwrap_or(buf.len());
            Some(String::from_utf16_lossy(&buf[..end]))
        }
    }

    #[test]
    fn stream_attributes_expose_bounded_filename_and_state_type() {
        let long_name = "x".repeat(300);
        let stream = MemoryStream::with_metadata(
            vec![1, 2, 3],
            StreamMetadata {
                file_name: Some(&long_name),
                ..StreamMetadata::new(StreamStateType::Project)
            },
        );
        unsafe {
            let mut name: String128 = [0; 128];
            assert_eq!(stream.getFileName(&mut name), kResultOk);
            assert_eq!(name[..MAX_STREAM_FILENAME_UNITS], [u16::from(b'x'); 127]);
            assert_eq!(name[MAX_STREAM_FILENAME_UNITS], 0);
        }
        assert_eq!(
            read_attribute(&stream, c"StateType").as_deref(),
            Some("Project")
        );
        // No source file was named, so the path attribute must be absent rather than empty.
        assert_eq!(read_attribute(&stream, c"FilePathString"), None);
    }

    /// A preset restore tells the plugin both that the bytes came from a preset and which
    /// file they came from; a project restore tells it neither.
    #[test]
    fn a_restore_stream_publishes_the_context_it_was_built_from() {
        let preset = create_state_restore_stream(
            vec![7],
            &StateContext::preset_from_path("/Users/me/Presets/Big Lead.vstpreset"),
        );
        assert_eq!(
            read_attribute(&preset, c"StateType").as_deref(),
            Some("TrackPreset")
        );
        assert_eq!(
            read_attribute(&preset, c"FilePathString").as_deref(),
            Some("/Users/me/Presets/Big Lead.vstpreset")
        );
        unsafe {
            let mut name: String128 = [0; 128];
            assert_eq!(preset.getFileName(&mut name), kResultOk);
            let end = name
                .iter()
                .position(|unit| *unit == 0)
                .unwrap_or(name.len());
            assert_eq!(String::from_utf16_lossy(&name[..end]), "Big Lead");
        }

        let pathless = create_state_restore_stream(vec![7], &StateContext::preset());
        assert_eq!(
            read_attribute(&pathless, c"StateType").as_deref(),
            Some("TrackPreset")
        );
        assert_eq!(read_attribute(&pathless, c"FilePathString"), None);

        let project = create_state_restore_stream(vec![7], &StateContext::Project);
        assert_eq!(
            read_attribute(&project, c"StateType").as_deref(),
            Some("Project")
        );
        assert_eq!(read_attribute(&project, c"FilePathString"), None);
    }

    #[test]
    fn com_read_covers_full_short_eof_zero_length_and_invalid_cases() {
        let stream = ComWrapper::new(MemoryStream::new(vec![10, 20, 30, 40, 50]));
        let stream = stream.to_com_ptr::<IBStream>().unwrap();

        unsafe {
            // 1. Full read.
            let mut buf = [0xEEu8; 4];
            let mut read = -1i32;
            assert_eq!(
                stream.read(buf.as_mut_ptr().cast(), 3, &mut read),
                kResultOk
            );
            assert_eq!(read, 3);
            assert_eq!(&buf, &[10, 20, 30, 0xEE]);

            // 2. Zero-length request leaves cursor and buffer untouched (including null buffer).
            read = -1;
            assert_eq!(
                stream.read(buf.as_mut_ptr().cast(), 0, &mut read),
                kResultOk
            );
            assert_eq!(read, 0);
            read = -1;
            assert_eq!(stream.read(ptr::null_mut(), 0, &mut read), kResultOk);
            assert_eq!(read, 0);
            let mut pos = -1i64;
            assert_eq!(stream.tell(&mut pos), kResultOk);
            assert_eq!(pos, 3);

            // 3. Nonzero short read succeeds with the exact remaining count.
            buf.fill(0xCC);
            read = -1;
            assert_eq!(
                stream.read(buf.as_mut_ptr().cast(), 4, &mut read),
                kResultOk
            );
            assert_eq!(read, 2);
            assert_eq!(&buf, &[40, 50, 0xCC, 0xCC]);

            // 4. Zero-byte EOF returns kResultOk with 0 bytes read and leaves buffer untouched
            //    (matching Steinberg's MemoryStream / BufferStream / ReadOnlyBStream).
            buf.fill(0xAA);
            read = -1;
            assert_eq!(
                stream.read(buf.as_mut_ptr().cast(), 4, &mut read),
                kResultOk
            );
            assert_eq!(read, 0);
            assert_eq!(&buf, &[0xAA, 0xAA, 0xAA, 0xAA]);

            // 5. Null `num_bytes_read` is allowed.
            assert_eq!(
                stream.read(buf.as_mut_ptr().cast(), 4, ptr::null_mut()),
                kResultOk
            );

            // 6. Invalid requests fail and zero `num_bytes_read` without moving the cursor.
            read = 99;
            assert_eq!(stream.read(ptr::null_mut(), 4, &mut read), kResultFalse);
            assert_eq!(read, 0);
            read = 99;
            assert_eq!(
                stream.read(buf.as_mut_ptr().cast(), -1, &mut read),
                kResultFalse
            );
            assert_eq!(read, 0);
            assert_eq!(
                stream.read(ptr::null_mut(), -1, ptr::null_mut()),
                kResultFalse
            );
            assert_eq!(stream.tell(&mut pos), kResultOk);
            assert_eq!(pos, 5);
        }
    }

    #[test]
    fn com_seek_and_read_boundaries_match_steinberg_memory_stream() {
        let stream = ComWrapper::new(MemoryStream::new(vec![1, 2, 3, 4]));
        let stream = stream.to_com_ptr::<IBStream>().unwrap();

        unsafe {
            // Seek past EOF, then read: returns kResultOk + 0 bytes and clamps cursor to len.
            let mut pos = -1i64;
            assert_eq!(stream.seek(10, 0, &mut pos), kResultOk);
            assert_eq!(pos, 10);
            let mut buf = [0xFFu8; 4];
            let mut read = -1i32;
            assert_eq!(
                stream.read(buf.as_mut_ptr().cast(), 4, &mut read),
                kResultOk
            );
            assert_eq!(read, 0);
            assert_eq!(buf, [0xFF; 4]);
            assert_eq!(stream.tell(&mut pos), kResultOk);
            assert_eq!(pos, 4);

            // Seek back from SEEK_END and read the tail.
            assert_eq!(stream.seek(-2, SEEK_END as i32, &mut pos), kResultOk);
            assert_eq!(pos, 2);
            assert_eq!(
                stream.read(buf.as_mut_ptr().cast(), 4, &mut read),
                kResultOk
            );
            assert_eq!(read, 2);
            assert_eq!(&buf[..2], &[3, 4]);

            // Negative seek past start clamps to 0.
            assert_eq!(stream.seek(-100, SEEK_CUR as i32, &mut pos), kResultOk);
            assert_eq!(pos, 0);
            assert_eq!(
                stream.read(buf.as_mut_ptr().cast(), 4, &mut read),
                kResultOk
            );
            assert_eq!(read, 4);
            assert_eq!(buf, [1, 2, 3, 4]);
        }
    }

    /// Pin compatibility with the two standard VST3 plugin state-reader patterns across
    /// empty, partial-chunk, and exact-chunk-multiple payloads:
    /// 1. Steinberg `copyStream` / JUCE `readFromUnknownStream` (`status == kResultOk && n > 0`)
    /// 2. Strict error-checking readers (`if status != kResultOk { err } if n == 0 { break }`)
    ///
    /// Returning `kResultFalse` at EOF would break pattern (2) on empty and exact-multiple
    /// streams; returning `kResultOk` with `num_bytes_read == 0` satisfies both.
    #[test]
    fn chunk_readers_handle_empty_partial_and_exact_multiple_streams() {
        const CHUNK: usize = 8;
        let cases: &[Vec<u8>] = &[
            Vec::new(),
            vec![1, 2, 3],
            (0..CHUNK as u8).collect(),
            (0..(CHUNK * 2) as u8).collect(),
            (0..(CHUNK * 2 + 5) as u8).collect(),
        ];

        for expected in cases {
            // Pattern 1: Steinberg copyStream / JUCE readFromUnknownStream.
            let stream = ComWrapper::new(MemoryStream::new(expected.clone()))
                .to_com_ptr::<IBStream>()
                .unwrap();
            let mut out = Vec::new();
            let mut buf = [0u8; CHUNK];
            loop {
                let mut read = 0i32;
                let status =
                    unsafe { stream.read(buf.as_mut_ptr().cast(), CHUNK as i32, &mut read) };
                if status != kResultOk || read <= 0 {
                    break;
                }
                out.extend_from_slice(&buf[..read as usize]);
            }
            assert_eq!(&out, expected);

            // Pattern 2: Strict error-checking chunk loop (treats non-kResultOk as I/O error).
            let stream = ComWrapper::new(MemoryStream::new(expected.clone()))
                .to_com_ptr::<IBStream>()
                .unwrap();
            let mut strict_out = Vec::new();
            loop {
                let mut read = 0i32;
                let status =
                    unsafe { stream.read(buf.as_mut_ptr().cast(), CHUNK as i32, &mut read) };
                assert_eq!(
                    status, kResultOk,
                    "EOF must return kResultOk with 0 bytes for strict chunk readers"
                );
                if read == 0 {
                    break;
                }
                strict_out.extend_from_slice(&buf[..read as usize]);
            }
            assert_eq!(&strict_out, expected);
        }
    }

    /// `IBStreamer::readRaw` ignores `tresult` and checks whether `numBytesRead == size`.
    #[test]
    fn ibstreamer_style_typed_reads_detect_truncation_at_eof() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0x1234_5678u32.to_le_bytes());
        bytes.extend_from_slice(&[0xAA, 0xBB]); // truncated second u32
        let stream = ComWrapper::new(MemoryStream::new(bytes))
            .to_com_ptr::<IBStream>()
            .unwrap();

        unsafe {
            let mut word = [0u8; 4];
            let mut read = 0i32;
            assert_eq!(
                stream.read(word.as_mut_ptr().cast(), 4, &mut read),
                kResultOk
            );
            assert_eq!(read, 4);
            assert_eq!(u32::from_le_bytes(word), 0x1234_5678);

            // Short read reports 2 != 4 -> IBStreamer treats as unexpected EOF.
            read = -1;
            assert_eq!(
                stream.read(word.as_mut_ptr().cast(), 4, &mut read),
                kResultOk
            );
            assert_eq!(read, 2);

            // Subsequent read at EOF reports 0 != 4.
            read = -1;
            assert_eq!(
                stream.read(word.as_mut_ptr().cast(), 4, &mut read),
                kResultOk
            );
            assert_eq!(read, 0);
        }
    }
}

#[cfg(test)]
mod linux_run_loop_tests {
    use super::*;

    #[test]
    fn x11_display_target_parsing() {
        assert_eq!(
            parse_x11_display_target(":0"),
            Some(X11DisplayTarget::UnixDisplay(0))
        );
        assert_eq!(
            parse_x11_display_target(":99.0"),
            Some(X11DisplayTarget::UnixDisplay(99))
        );
        assert_eq!(
            parse_x11_display_target("unix/:1.2"),
            Some(X11DisplayTarget::UnixDisplay(1))
        );
        assert_eq!(
            parse_x11_display_target("local/:3"),
            Some(X11DisplayTarget::UnixDisplay(3))
        );
        assert_eq!(
            parse_x11_display_target("localhost:10.0"),
            Some(X11DisplayTarget::TcpPort(6010))
        );
        assert_eq!(
            parse_x11_display_target("127.0.0.1:0"),
            Some(X11DisplayTarget::TcpPort(6000))
        );
        assert_eq!(
            parse_x11_display_target("[::1]:12.1"),
            Some(X11DisplayTarget::TcpPort(6012))
        );
        assert_eq!(
            parse_x11_display_target("tcp/10.0.0.2:5"),
            Some(X11DisplayTarget::TcpPort(6005))
        );
        assert_eq!(
            parse_x11_display_target("/tmp/custom-x11-sock"),
            Some(X11DisplayTarget::UnixPath("/tmp/custom-x11-sock"))
        );

        assert_eq!(parse_x11_display_target(""), None);
        assert_eq!(parse_x11_display_target(":"), None);
        assert_eq!(parse_x11_display_target(":abc"), None);
        assert_eq!(parse_x11_display_target(":0.abc"), None);
        assert_eq!(parse_x11_display_target(":0.0.0"), None);
        assert_eq!(parse_x11_display_target("tcp/:0"), None);
        assert_eq!(parse_x11_display_target("localhost:65000"), None);
    }

    #[test]
    fn x11_unix_socket_path_classification() {
        // Standard filesystem Unix paths.
        assert!(is_x11_unix_socket_path(b"/tmp/.X11-unix/X0\0", None));
        assert!(is_x11_unix_socket_path(b"/tmp/.X11-unix/X99", None));

        // Linux abstract namespace Unix paths (leading NUL byte).
        assert!(is_x11_unix_socket_path(b"\0/tmp/.X11-unix/X0", None));
        assert!(is_x11_unix_socket_path(b"\0/tmp/.X11-unix/X42\0", None));

        // Explicit custom Unix socket path in DISPLAY.
        assert!(is_x11_unix_socket_path(
            b"/run/user/1000/custom-x11\0",
            Some("/run/user/1000/custom-x11")
        ));
        assert!(!is_x11_unix_socket_path(
            b"/run/user/1000/custom-x11\0",
            Some(":0")
        ));

        // Unnamed sockets (socketpair) and non-X11 Unix sockets must NOT match.
        assert!(!is_x11_unix_socket_path(b"", None));
        assert!(!is_x11_unix_socket_path(b"\0", None));
        assert!(!is_x11_unix_socket_path(b"/tmp/.X11-unix/X", None));
        assert!(!is_x11_unix_socket_path(b"/tmp/.X11-unix/X0a", None));
        assert!(!is_x11_unix_socket_path(b"/tmp/.X11-unix/X0/extra", None));
        assert!(!is_x11_unix_socket_path(b"\0/tmp/.X11-unix/X0\0junk", None));
        assert!(!is_x11_unix_socket_path(b"/run/user/1000/bus\0", None));
        assert!(!is_x11_unix_socket_path(b"\0/tmp/not-x11\0", None));
    }

    #[cfg(target_os = "linux")]
    mod linux {
        use super::*;
        use std::os::fd::AsRawFd;
        use vst3::Steinberg::Linux::{
            FileDescriptor, IEventHandler, IEventHandlerTrait, IRunLoop, IRunLoopTrait,
            ITimerHandler, ITimerHandlerTrait,
        };

        struct CountingEventHandler {
            drops: Arc<AtomicUsize>,
        }

        impl Class for CountingEventHandler {
            type Interfaces = (IEventHandler,);
        }

        impl IEventHandlerTrait for CountingEventHandler {
            unsafe fn onFDIsSet(&self, _fd: FileDescriptor) {}
        }

        impl Drop for CountingEventHandler {
            fn drop(&mut self) {
                self.drops.fetch_add(1, Ordering::SeqCst);
            }
        }

        struct ReentrantDropTimerHandler {
            drops: Arc<AtomicUsize>,
            reenter_run_loop: Option<ComPtr<IRunLoop>>,
        }

        impl Class for ReentrantDropTimerHandler {
            type Interfaces = (ITimerHandler,);
        }

        impl ITimerHandlerTrait for ReentrantDropTimerHandler {
            unsafe fn onTimer(&self) {}
        }

        impl Drop for ReentrantDropTimerHandler {
            fn drop(&mut self) {
                self.drops.fetch_add(1, Ordering::SeqCst);
                if let Some(ref run_loop) = self.reenter_run_loop {
                    // Re-entering IRunLoop during COM Release must not deadlock.
                    unsafe {
                        let _ = run_loop.unregisterTimer(ptr::null_mut());
                    }
                }
            }
        }

        struct OwnedFd(libc::c_int);

        impl Drop for OwnedFd {
            fn drop(&mut self) {
                if self.0 >= 0 {
                    unsafe {
                        libc::close(self.0);
                    }
                }
            }
        }

        fn make_pipe() -> (OwnedFd, OwnedFd) {
            let mut fds = [-1; 2];
            assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
            (OwnedFd(fds[0]), OwnedFd(fds[1]))
        }

        fn bind_and_connect_abstract_unix(
            name: &[u8],
            sock_type: libc::c_int,
        ) -> (OwnedFd, OwnedFd) {
            let server = unsafe { libc::socket(libc::AF_UNIX, sock_type, 0) };
            assert!(server >= 0);
            let server = OwnedFd(server);

            let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
            addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
            let sun_path_offset = std::mem::offset_of!(libc::sockaddr_un, sun_path);
            assert!(name.len() < addr.sun_path.len());
            addr.sun_path[0] = 0;
            for (dst, &byte) in addr.sun_path[1..1 + name.len()].iter_mut().zip(name) {
                *dst = byte as c_char;
            }
            let addr_len = (sun_path_offset + 1 + name.len()) as libc::socklen_t;

            assert_eq!(
                unsafe {
                    libc::bind(
                        server.0,
                        (&addr as *const libc::sockaddr_un).cast(),
                        addr_len,
                    )
                },
                0,
                "bind abstract unix socket failed: {}",
                std::io::Error::last_os_error()
            );
            if sock_type == libc::SOCK_STREAM {
                assert_eq!(unsafe { libc::listen(server.0, 4) }, 0);
            }

            let client = unsafe { libc::socket(libc::AF_UNIX, sock_type, 0) };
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
                "connect abstract unix socket failed: {}",
                std::io::Error::last_os_error()
            );
            (server, client)
        }

        #[test]
        fn host_application_exposes_linux_run_loop_and_shares_registry_with_plug_frame() {
            let host_app = create_host_application();
            let shared_registry = host_app.run_loop();
            let host_ctx = host_app
                .to_com_ptr::<IHostApplication>()
                .expect("IHostApplication");
            let host_run_loop = host_ctx
                .cast::<IRunLoop>()
                .expect("HostApplication must expose Steinberg::Linux::IRunLoop");

            let plug_frame =
                create_host_plug_frame(Arc::new(Mutex::new(None)), shared_registry.clone());
            let frame_run_loop = plug_frame
                .to_com_ptr::<IPlugFrame>()
                .expect("IPlugFrame")
                .cast::<IRunLoop>()
                .expect("HostPlugFrame must expose Steinberg::Linux::IRunLoop");

            let (pipe_r1, _pipe_w1) = make_pipe();
            let (pipe_r2, _pipe_w2) = make_pipe();

            let host_fd_drops = Arc::new(AtomicUsize::new(0));
            let frame_fd_drops = Arc::new(AtomicUsize::new(0));
            let host_timer_drops = Arc::new(AtomicUsize::new(0));
            let frame_timer_drops = Arc::new(AtomicUsize::new(0));

            let host_fd_handler = ComWrapper::new(CountingEventHandler {
                drops: host_fd_drops.clone(),
            })
            .to_com_ptr::<IEventHandler>()
            .unwrap();
            let frame_fd_handler = ComWrapper::new(CountingEventHandler {
                drops: frame_fd_drops.clone(),
            })
            .to_com_ptr::<IEventHandler>()
            .unwrap();
            let host_timer_handler = ComWrapper::new(ReentrantDropTimerHandler {
                drops: host_timer_drops.clone(),
                reenter_run_loop: Some(host_run_loop.clone()),
            })
            .to_com_ptr::<ITimerHandler>()
            .unwrap();
            let frame_timer_handler = ComWrapper::new(ReentrantDropTimerHandler {
                drops: frame_timer_drops.clone(),
                reenter_run_loop: Some(frame_run_loop.clone()),
            })
            .to_com_ptr::<ITimerHandler>()
            .unwrap();

            unsafe {
                // Invalid arguments rejected.
                assert_eq!(
                    host_run_loop.registerEventHandler(ptr::null_mut(), pipe_r1.0),
                    kInvalidArgument
                );
                assert_eq!(
                    host_run_loop.registerEventHandler(host_fd_handler.as_ptr(), -1),
                    kInvalidArgument
                );
                assert_eq!(
                    host_run_loop.unregisterEventHandler(ptr::null_mut()),
                    kInvalidArgument
                );
                assert_eq!(
                    host_run_loop.registerTimer(ptr::null_mut(), 10),
                    kInvalidArgument
                );
                assert_eq!(
                    host_run_loop.unregisterTimer(ptr::null_mut()),
                    kInvalidArgument
                );

                // Register through both host context and plug frame.
                assert_eq!(
                    host_run_loop.registerEventHandler(host_fd_handler.as_ptr(), pipe_r1.0),
                    kResultOk
                );
                // Re-registering identical (handler, fd) deduplicates.
                assert_eq!(
                    host_run_loop.registerEventHandler(host_fd_handler.as_ptr(), pipe_r1.0),
                    kResultOk
                );
                assert_eq!(
                    frame_run_loop.registerEventHandler(frame_fd_handler.as_ptr(), pipe_r2.0),
                    kResultOk
                );
                assert_eq!(
                    host_run_loop.registerTimer(host_timer_handler.as_ptr(), 15),
                    kResultOk
                );
                // Re-registering same timer updates interval instead of duplicating.
                assert_eq!(
                    host_run_loop.registerTimer(host_timer_handler.as_ptr(), 25),
                    kResultOk
                );
                assert_eq!(
                    frame_run_loop.registerTimer(frame_timer_handler.as_ptr(), 20),
                    kResultOk
                );
            }

            {
                let reg = shared_registry.lock().unwrap();
                assert_eq!(reg.handlers.len(), 2);
                assert_eq!(reg.timers.len(), 2);
                assert_eq!(reg.handlers[0].owner, RunLoopOwner::HostContext);
                assert_eq!(reg.handlers[1].owner, RunLoopOwner::PlugFrame);
                assert_eq!(reg.timers[0].owner, RunLoopOwner::HostContext);
                assert_eq!(reg.timers[0].interval_ms, 25);
                assert_eq!(reg.timers[1].owner, RunLoopOwner::PlugFrame);
            }

            // Drop local ComPtrs so the registry owns the only remaining references.
            drop(host_fd_handler);
            drop(frame_fd_handler);
            drop(host_timer_handler);
            drop(frame_timer_handler);
            assert_eq!(host_fd_drops.load(Ordering::SeqCst), 0);
            assert_eq!(frame_fd_drops.load(Ordering::SeqCst), 0);
            assert_eq!(host_timer_drops.load(Ordering::SeqCst), 0);
            assert_eq!(frame_timer_drops.load(Ordering::SeqCst), 0);

            // Clearing PlugFrame entries releases only editor registrations (and
            // runs re-entrant Drop safely outside the mutex lock).
            clear_run_loop_owner(&shared_registry, RunLoopOwner::PlugFrame);
            assert_eq!(frame_fd_drops.load(Ordering::SeqCst), 1);
            assert_eq!(frame_timer_drops.load(Ordering::SeqCst), 1);
            assert_eq!(host_fd_drops.load(Ordering::SeqCst), 0);
            assert_eq!(host_timer_drops.load(Ordering::SeqCst), 0);

            // Cross-interface unregistration: unregister a HostContext timer via PlugFrame.
            {
                let timer_ptr = shared_registry.lock().unwrap().timers[0].handler.as_ptr();
                assert_eq!(
                    unsafe { frame_run_loop.unregisterTimer(timer_ptr) },
                    kResultOk
                );
            }
            assert_eq!(host_timer_drops.load(Ordering::SeqCst), 1);

            // Shutdown clears remaining HostContext entries and rejects late registrations.
            host_app.shutdown_run_loop();
            assert_eq!(host_fd_drops.load(Ordering::SeqCst), 1);

            let late_drops = Arc::new(AtomicUsize::new(0));
            let late_handler = ComWrapper::new(CountingEventHandler {
                drops: late_drops.clone(),
            })
            .to_com_ptr::<IEventHandler>()
            .unwrap();
            assert_eq!(
                unsafe { host_run_loop.registerEventHandler(late_handler.as_ptr(), pipe_r1.0) },
                kResultFalse
            );
            drop(late_handler);
            assert_eq!(
                late_drops.load(Ordering::SeqCst),
                1,
                "post-shutdown registration must not retain plugin COM pointers"
            );
        }

        #[test]
        fn classify_real_linux_fds_distinguishes_x11_from_non_x11() {
            // 1. Pipe -> Other.
            let (pipe_r, _pipe_w) = make_pipe();
            assert_eq!(
                classify_run_loop_fd_with_display(pipe_r.0, Some(":0")),
                RunLoopFdKind::Other
            );

            // 2. Unnamed socketpair -> Other.
            let mut sp = [-1; 2];
            assert_eq!(
                unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, sp.as_mut_ptr()) },
                0
            );
            let (_sp0, sp1) = (OwnedFd(sp[0]), OwnedFd(sp[1]));
            assert_eq!(
                classify_run_loop_fd_with_display(sp1.0, Some(":0")),
                RunLoopFdKind::Other
            );

            // 3. Abstract non-X11 Unix stream socket -> Other.
            let pid = std::process::id();
            let non_x11_name = format!("/tmp/vst3-host-non-x11-{pid}");
            let (_non_x11_srv, non_x11_cli) =
                bind_and_connect_abstract_unix(non_x11_name.as_bytes(), libc::SOCK_STREAM);
            assert_eq!(
                classify_run_loop_fd_with_display(non_x11_cli.0, Some(":0")),
                RunLoopFdKind::Other
            );

            // 4. Abstract X11 Unix stream socket -> X11Connection.
            let x11_abstract_name = format!("/tmp/.X11-unix/X{}", 9000 + (pid % 1000));
            let (_x11_srv, x11_cli) =
                bind_and_connect_abstract_unix(x11_abstract_name.as_bytes(), libc::SOCK_STREAM);
            assert_eq!(
                classify_run_loop_fd_with_display(x11_cli.0, None),
                RunLoopFdKind::X11Connection
            );

            // 5. Abstract X11 Unix datagram socket (wrong SO_TYPE) -> Other.
            let x11_dgram_name = format!("/tmp/.X11-unix/X{}", 8000 + (pid % 1000));
            let (_dgram_srv, dgram_cli) =
                bind_and_connect_abstract_unix(x11_dgram_name.as_bytes(), libc::SOCK_DGRAM);
            assert_eq!(
                classify_run_loop_fd_with_display(dgram_cli.0, None),
                RunLoopFdKind::Other
            );

            // 6. Filesystem custom DISPLAY Unix socket -> X11Connection only when DISPLAY matches.
            let custom_path = std::env::temp_dir().join(format!("vst3-host-x11-{pid}.sock"));
            let _ = std::fs::remove_file(&custom_path);
            let custom_listener =
                std::os::unix::net::UnixListener::bind(&custom_path).expect("bind unix sock");
            let custom_stream =
                std::os::unix::net::UnixStream::connect(&custom_path).expect("connect unix sock");
            let custom_str = custom_path.to_string_lossy().into_owned();
            assert_eq!(
                classify_run_loop_fd_with_display(
                    custom_stream.as_raw_fd(),
                    Some(custom_str.as_str())
                ),
                RunLoopFdKind::X11Connection
            );
            assert_eq!(
                classify_run_loop_fd_with_display(custom_stream.as_raw_fd(), Some(":0")),
                RunLoopFdKind::Other
            );
            drop(custom_stream);
            drop(custom_listener);
            let _ = std::fs::remove_file(&custom_path);

            // 7. Loopback TCP X11 display port -> X11Connection only when DISPLAY matches port.
            let tcp_listener =
                std::net::TcpListener::bind("127.0.0.1:0").expect("bind tcp loopback");
            let port = tcp_listener.local_addr().unwrap().port();
            let tcp_client =
                std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect tcp loopback");
            if let Some(display_num) = port.checked_sub(6000) {
                let matching_display = format!("127.0.0.1:{display_num}.0");
                assert_eq!(
                    classify_run_loop_fd_with_display(
                        tcp_client.as_raw_fd(),
                        Some(&matching_display)
                    ),
                    RunLoopFdKind::X11Connection
                );
                let wrong_display = format!("127.0.0.1:{}.0", display_num.wrapping_add(1));
                assert_eq!(
                    classify_run_loop_fd_with_display(tcp_client.as_raw_fd(), Some(&wrong_display)),
                    RunLoopFdKind::Other
                );
                assert_eq!(
                    classify_run_loop_fd_with_display(tcp_client.as_raw_fd(), Some(":0")),
                    RunLoopFdKind::Other
                );

                // UDP socket connected to the same port must NOT match TCP X11.
                let udp_socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind udp");
                udp_socket
                    .connect(("127.0.0.1", port))
                    .expect("connect udp");
                assert_eq!(
                    classify_run_loop_fd_with_display(
                        udp_socket.as_raw_fd(),
                        Some(&matching_display)
                    ),
                    RunLoopFdKind::Other
                );
            }
        }
    }
}
