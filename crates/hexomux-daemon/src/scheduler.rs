//! Per-terminal indexed subscription scheduler, priority fairness, coalescing, and bounded
//! staging memory accounting for `hexomuxd`.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hexomux_proto::{
    Capabilities, Frame, Incarnation, Message, ProtocolError, SubscriptionPriority, TerminalId,
    TerminalModes, TerminalRef,
};
use serde::Serialize;
use tokio::sync::Notify;

use crate::shard::{PublishedGrid, TerminalHandle};

/// Default per-client outbound staging memory ceiling (2 MiB).
pub const DEFAULT_PER_CLIENT_STAGING_LIMIT_BYTES: usize = 2 * 1024 * 1024;
/// Default daemon-wide outbound staging memory ceiling across all clients (32 MiB).
pub const DEFAULT_TOTAL_STAGING_LIMIT_BYTES: usize = 32 * 1024 * 1024;
/// Default bounded ordered control/event queue capacity per client.
pub const DEFAULT_PER_CLIENT_EVENT_QUEUE_LIMIT: usize = 256;
/// Default stalled-writer disconnect timeout when a reader stops draining its socket.
pub const DEFAULT_STALLED_WRITER_TIMEOUT: Duration = Duration::from_secs(5);
/// Default sequence gap threshold that triggers an atomic `GRID_SNAPSHOT` laggard resync.
pub const DEFAULT_LAGGARD_RESYNC_SEQ_GAP: u64 = 64;
/// Default kernel `SO_SNDBUF` cap (8 KiB) on client Unix sockets so bursting background siblings
/// cannot build a 200+ KiB kernel FIFO backlog ahead of focused `High`-priority keystroke echoes.
pub const DEFAULT_SOCKET_SEND_BUFFER_BYTES: usize = 8 * 1024;
/// Duration of the interactive echo boost window after a client sends input to a `High`-priority
/// terminal so keystroke echo frames are never artificially delayed by FPS pacing.
pub const ECHO_BOOST_WINDOW: Duration = Duration::from_millis(50);

/// Backpressure, staging-memory, and laggard-resync bounds for `hexomuxd`.
#[derive(Debug, Clone)]
pub struct BackpressureConfig {
    /// Maximum outbound staged bytes allowed for a single connected client.
    pub per_client_staging_limit_bytes: usize,
    /// Maximum outbound staged bytes allowed globally across all connected clients.
    pub total_staging_limit_bytes: usize,
    /// Maximum pending ordered control replies & terminal events per client.
    pub per_client_event_queue_limit: usize,
    /// Maximum time a client socket may remain completely unwritable with pending staged bytes
    /// before the server cleanly disconnects the stalled reader.
    pub stalled_writer_timeout: Duration,
    /// If a subscriber lags by at least this many `frame_seq` updates, resync cleanly with a
    /// single atomic `GRID_SNAPSHOT` instead of sending incremental row updates.
    pub laggard_resync_seq_gap: u64,
    /// Kernel `SO_SNDBUF` target size on accepted client sockets (`0` keeps OS default).
    pub socket_send_buffer_bytes: usize,
}

impl Default for BackpressureConfig {
    fn default() -> Self {
        Self {
            per_client_staging_limit_bytes: DEFAULT_PER_CLIENT_STAGING_LIMIT_BYTES,
            total_staging_limit_bytes: DEFAULT_TOTAL_STAGING_LIMIT_BYTES,
            per_client_event_queue_limit: DEFAULT_PER_CLIENT_EVENT_QUEUE_LIMIT,
            stalled_writer_timeout: DEFAULT_STALLED_WRITER_TIMEOUT,
            laggard_resync_seq_gap: DEFAULT_LAGGARD_RESYNC_SEQ_GAP,
            socket_send_buffer_bytes: DEFAULT_SOCKET_SEND_BUFFER_BYTES,
        }
    }
}

/// Point-in-time snapshot of daemon scheduler, queue-peak, and backpressure metrics.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SchedulerMetricsSnapshot {
    pub per_client_staging_limit_bytes: usize,
    pub total_staging_limit_bytes: usize,
    pub current_total_staging_bytes: usize,
    pub peak_total_staging_bytes: usize,
    pub peak_per_client_staging_bytes: usize,
    pub peak_dirty_queue_len: usize,
    pub peak_ctrl_queue_len: usize,
    pub coalesced_frames: u64,
    pub laggard_resyncs: u64,
    pub stalled_disconnects: u64,
    pub high_priority_frames_sent: u64,
    pub normal_priority_frames_sent: u64,
    pub low_priority_frames_sent: u64,
}

/// Epoch duration for tracking concurrently active background terminals (150ms).
const ACTIVE_BG_EPOCH_MS: u64 = 150;

/// Lock-free epoch counter of concurrently active background terminals.
///
/// Allows `hexomuxd` to run single active background terminals at full 60 FPS (16ms) while
/// smoothly coalescing 64–256 simultaneously flooding siblings into bounded per-terminal cadences
/// without ever touching `High`-priority focused terminals (always 0ms).
pub struct ActiveBgTracker {
    origin: Instant,
    epoch_idx: AtomicU64,
    cur_count: AtomicUsize,
    prev_count: AtomicUsize,
}

impl Default for ActiveBgTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl ActiveBgTracker {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
            epoch_idx: AtomicU64::new(0),
            cur_count: AtomicUsize::new(0),
            prev_count: AtomicUsize::new(0),
        }
    }

    pub fn current_epoch(&self) -> u64 {
        (self.origin.elapsed().as_millis() as u64) / ACTIVE_BG_EPOCH_MS
    }

    pub fn record_active(&self, epoch: u64) {
        let stored = self.epoch_idx.load(Ordering::Acquire);
        if epoch == stored {
            self.cur_count.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if epoch > stored
            && self
                .epoch_idx
                .compare_exchange(stored, epoch, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            let prev = self.cur_count.swap(1, Ordering::AcqRel);
            if epoch == stored + 1 {
                self.prev_count.store(prev, Ordering::Release);
            } else {
                // Idle gap > 1 epoch: clear stale history immediately.
                self.prev_count.store(0, Ordering::Release);
            }
            return;
        }
        self.cur_count.fetch_add(1, Ordering::Relaxed);
    }

    pub fn active_count(&self) -> usize {
        let now_ep = self.current_epoch();
        let stored = self.epoch_idx.load(Ordering::Acquire);
        if now_ep > stored + 1 {
            return 0;
        }
        if now_ep == stored + 1 {
            return self.cur_count.load(Ordering::Relaxed);
        }
        self.cur_count
            .load(Ordering::Relaxed)
            .max(self.prev_count.load(Ordering::Relaxed))
    }

    /// Recommended coalescing interval for server-managed (`max_fps == 0`) background terminals.
    pub fn adaptive_bg_interval(&self) -> Duration {
        let n = self.active_count();
        let ms = match n {
            0..=4 => 8,
            5..=16 => 20,
            17..=48 => 30,
            49..=80 => 32,
            81..=140 => 45,
            _ => 75,
        };
        Duration::from_millis(ms)
    }
}

/// Shared atomic accounting for per-client and daemon-wide outbound staging memory and queue peaks.
pub struct StagingBudget {
    per_client_limit: usize,
    total_limit: usize,
    total_bytes: AtomicUsize,
    peak_total_bytes: AtomicUsize,
    peak_per_client_bytes: AtomicUsize,
    peak_dirty_queue_len: AtomicUsize,
    peak_ctrl_queue_len: AtomicUsize,
    coalesced_frames: AtomicU64,
    laggard_resyncs: AtomicU64,
    stalled_disconnects: AtomicU64,
    high_frames_sent: AtomicU64,
    normal_frames_sent: AtomicU64,
    low_frames_sent: AtomicU64,
}

impl StagingBudget {
    pub fn new(cfg: &BackpressureConfig) -> Self {
        Self {
            per_client_limit: cfg.per_client_staging_limit_bytes.max(64 * 1024),
            total_limit: cfg
                .total_staging_limit_bytes
                .max(cfg.per_client_staging_limit_bytes.max(64 * 1024)),
            total_bytes: AtomicUsize::new(0),
            peak_total_bytes: AtomicUsize::new(0),
            peak_per_client_bytes: AtomicUsize::new(0),
            peak_dirty_queue_len: AtomicUsize::new(0),
            peak_ctrl_queue_len: AtomicUsize::new(0),
            coalesced_frames: AtomicU64::new(0),
            laggard_resyncs: AtomicU64::new(0),
            stalled_disconnects: AtomicU64::new(0),
            high_frames_sent: AtomicU64::new(0),
            normal_frames_sent: AtomicU64::new(0),
            low_frames_sent: AtomicU64::new(0),
        }
    }

    pub fn per_client_limit(&self) -> usize {
        self.per_client_limit
    }

    pub fn total_limit(&self) -> usize {
        self.total_limit
    }

    pub fn current_total_bytes(&self) -> usize {
        self.total_bytes.load(Ordering::Relaxed)
    }

    /// Attempt to reserve `bytes` from both `client_bytes` and the global staging budget.
    ///
    /// Returns `None` if either the per-client or global staging bound would be exceeded.
    pub fn try_acquire(
        self: &Arc<Self>,
        client_bytes: &Arc<AtomicUsize>,
        bytes: usize,
    ) -> Option<StagingLease> {
        if bytes == 0 {
            return Some(StagingLease {
                bytes: 0,
                budget: Arc::clone(self),
                client_bytes: Arc::clone(client_bytes),
            });
        }

        // 1. Reserve against per-client limit via CAS loop.
        let new_client = loop {
            let cur = client_bytes.load(Ordering::Relaxed);
            let next = cur.checked_add(bytes)?;
            if next > self.per_client_limit {
                return None;
            }
            if client_bytes
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                break next;
            }
        };

        // 2. Reserve against global limit via CAS loop (rolling back client on overflow).
        let new_total = loop {
            let cur = self.total_bytes.load(Ordering::Relaxed);
            let Some(next) = cur.checked_add(bytes) else {
                client_bytes.fetch_sub(bytes, Ordering::AcqRel);
                return None;
            };
            if next > self.total_limit {
                client_bytes.fetch_sub(bytes, Ordering::AcqRel);
                return None;
            }
            if self
                .total_bytes
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                break next;
            }
        };

        update_max(&self.peak_per_client_bytes, new_client);
        update_max(&self.peak_total_bytes, new_total);

        Some(StagingLease {
            bytes,
            budget: Arc::clone(self),
            client_bytes: Arc::clone(client_bytes),
        })
    }

    pub fn record_dirty_queue_len(&self, len: usize) {
        update_max(&self.peak_dirty_queue_len, len);
    }

    pub fn record_ctrl_queue_len(&self, len: usize) {
        update_max(&self.peak_ctrl_queue_len, len);
    }

    pub fn record_coalesced(&self) {
        self.coalesced_frames.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_laggard_resync(&self) {
        self.laggard_resyncs.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_stalled_disconnect(&self) {
        self.stalled_disconnects.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_frame_sent(&self, prio: SubscriptionPriority) {
        match prio {
            SubscriptionPriority::High => {
                self.high_frames_sent.fetch_add(1, Ordering::Relaxed);
            }
            SubscriptionPriority::Normal => {
                self.normal_frames_sent.fetch_add(1, Ordering::Relaxed);
            }
            SubscriptionPriority::Low | SubscriptionPriority::Paused => {
                self.low_frames_sent.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    pub fn snapshot(&self) -> SchedulerMetricsSnapshot {
        SchedulerMetricsSnapshot {
            per_client_staging_limit_bytes: self.per_client_limit,
            total_staging_limit_bytes: self.total_limit,
            current_total_staging_bytes: self.total_bytes.load(Ordering::Relaxed),
            peak_total_staging_bytes: self.peak_total_bytes.load(Ordering::Relaxed),
            peak_per_client_staging_bytes: self.peak_per_client_bytes.load(Ordering::Relaxed),
            peak_dirty_queue_len: self.peak_dirty_queue_len.load(Ordering::Relaxed),
            peak_ctrl_queue_len: self.peak_ctrl_queue_len.load(Ordering::Relaxed),
            coalesced_frames: self.coalesced_frames.load(Ordering::Relaxed),
            laggard_resyncs: self.laggard_resyncs.load(Ordering::Relaxed),
            stalled_disconnects: self.stalled_disconnects.load(Ordering::Relaxed),
            high_priority_frames_sent: self.high_frames_sent.load(Ordering::Relaxed),
            normal_priority_frames_sent: self.normal_frames_sent.load(Ordering::Relaxed),
            low_priority_frames_sent: self.low_frames_sent.load(Ordering::Relaxed),
        }
    }
}

/// RAII byte reservation against both per-client and daemon-wide staging budgets.
pub struct StagingLease {
    bytes: usize,
    budget: Arc<StagingBudget>,
    client_bytes: Arc<AtomicUsize>,
}

impl StagingLease {
    pub fn bytes(&self) -> usize {
        self.bytes
    }
}

impl Drop for StagingLease {
    fn drop(&mut self) {
        if self.bytes > 0 {
            self.client_bytes.fetch_sub(self.bytes, Ordering::AcqRel);
            self.budget
                .total_bytes
                .fetch_sub(self.bytes, Ordering::AcqRel);
        }
    }
}

/// Bounded outbound byte queue for a single connected client, backed by [`StagingBudget`].
pub struct OutboundStager {
    chunks: VecDeque<(Vec<u8>, usize, StagingLease)>,
    buffered_bytes: usize,
    budget: Arc<StagingBudget>,
    client_bytes: Arc<AtomicUsize>,
}

impl OutboundStager {
    pub fn new(budget: Arc<StagingBudget>, client_bytes: Arc<AtomicUsize>) -> Self {
        Self {
            chunks: VecDeque::new(),
            buffered_bytes: 0,
            budget,
            client_bytes,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.buffered_bytes == 0
    }

    pub fn buffered_bytes(&self) -> usize {
        self.buffered_bytes
    }

    /// Soft watermark above which `writer_loop` flushes the socket before staging more visual
    /// grid frames so superseded visual updates stay coalesced in the O(1) dirty set and never
    /// accumulate head-of-line backlog ahead of focused `High`-priority frames.
    pub fn visual_soft_limit(&self) -> usize {
        (self.budget.per_client_limit() / 64).clamp(4 * 1024, 8 * 1024)
    }

    /// Try to stage `bytes` under both per-client and global staging limits.
    pub fn try_push(&mut self, bytes: Vec<u8>) -> Result<(), Vec<u8>> {
        if bytes.is_empty() {
            return Ok(());
        }
        let len = bytes.len();
        match self.budget.try_acquire(&self.client_bytes, len) {
            Some(lease) => {
                self.buffered_bytes += len;
                self.chunks.push_back((bytes, 0, lease));
                Ok(())
            }
            None => Err(bytes),
        }
    }

    /// Return the next contiguous unwritten slice at the head of the staging queue.
    pub fn front_slice(&self) -> Option<&[u8]> {
        self.chunks.front().map(|(buf, off, _)| &buf[*off..])
    }

    /// Advance the front chunk by `n` written bytes, releasing its [`StagingLease`] once drained.
    pub fn consume(&mut self, n: usize) {
        if let Some((buf, off, _)) = self.chunks.front_mut() {
            *off += n;
            self.buffered_bytes = self.buffered_bytes.saturating_sub(n);
            if *off >= buf.len() {
                // Dropping the tuple drops StagingLease and decrements atomic staging counters.
                self.chunks.pop_front();
            }
        }
    }
}

/// Per-subscription state owned by a client's [`ClientInbox`].
pub struct ClientSub {
    pub handle: Arc<TerminalHandle>,
    pub incarnation: Incarnation,
    pub priority: SubscriptionPriority,
    pub explicit_read_only: bool,
    pub effective_max_fps: u16,
    /// True when the client explicitly requested `max_fps > 0`; false when server-managed (`0`),
    /// avoiding double-throttling on top of the shard actor's adaptive coalescing cadence.
    pub explicit_fps: bool,
    pub last_sent_seq: u64,
    pub last_sent_at: Instant,
    pub force_snapshot: bool,
    pub dirty: bool,
    pub urgent: bool,
    pub in_queue: bool,
    pub echo_boost_until: Option<Instant>,
    pub event_task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for ClientSub {
    fn drop(&mut self) {
        if let Some(task) = self.event_task.take() {
            task.abort();
        }
    }
}

/// Apply capability-downgrade masking to outbound grid frames so clients that did not negotiate
/// `CAP_EVENTS_HYPERLINKS`, `CAP_KITTY_KEYBOARD`, or `CAP_SYNCHRONIZED_OUTPUT` never observe
/// unnegotiated cell hyperlink IDs or capability-gated mode flags.
pub fn downgrade_grid_message(msg: &mut Message, negotiated_caps: Capabilities) {
    let allow_links = negotiated_caps.contains(Capabilities::EVENTS_HYPERLINKS);
    let allow_kitty = negotiated_caps.contains(Capabilities::KITTY_KEYBOARD);
    let allow_sync = negotiated_caps.contains(Capabilities::SYNCHRONIZED_OUTPUT);
    if allow_links && allow_kitty && allow_sync {
        return;
    }
    match msg {
        Message::GridSnapshot {
            modes, rows_data, ..
        } => {
            if !allow_kitty {
                modes.0 &= !TerminalModes::KITTY_KEYBOARD_ACTIVE;
            }
            if !allow_sync {
                modes.0 &= !TerminalModes::SYNCHRONIZED_OUTPUT;
            }
            if !allow_links {
                for row in rows_data {
                    for cell in &mut row.cells {
                        cell.style.hyperlink_id = 0;
                    }
                }
            }
        }
        Message::GridUpdate {
            modes, dirty_rows, ..
        } => {
            if !allow_kitty {
                modes.0 &= !TerminalModes::KITTY_KEYBOARD_ACTIVE;
            }
            if !allow_sync {
                modes.0 &= !TerminalModes::SYNCHRONIZED_OUTPUT;
            }
            if !allow_links {
                for dr in dirty_rows {
                    for cell in &mut dr.row.cells {
                        cell.style.hyperlink_id = 0;
                    }
                }
            }
        }
        _ => {}
    }
}

fn can_use_preencoded_wire(grid: &crate::vt::CanonicalGrid, negotiated_caps: Capabilities) -> bool {
    let allow_links = negotiated_caps.contains(Capabilities::EVENTS_HYPERLINKS);
    let allow_kitty = negotiated_caps.contains(Capabilities::KITTY_KEYBOARD);
    let allow_sync = negotiated_caps.contains(Capabilities::SYNCHRONIZED_OUTPUT);
    (allow_links || !grid.has_hyperlinks)
        && (allow_kitty || (grid.modes.0 & TerminalModes::KITTY_KEYBOARD_ACTIVE) == 0)
        && (allow_sync || (grid.modes.0 & TerminalModes::SYNCHRONIZED_OUTPUT) == 0)
}

/// Snapshot of a due visual frame popped from [`ClientInbox`] for encoding outside the lock.
pub struct DueGridWork {
    pub terminal_id: TerminalId,
    pub priority: SubscriptionPriority,
    pub published: PublishedGrid,
    pub base_seq: u64,
    pub force_snapshot: bool,
    pub laggard_resync: bool,
}

impl DueGridWork {
    pub fn encode_frames(
        self,
        negotiated_caps: Capabilities,
        max_frame_payload: u32,
        stream_id: u32,
    ) -> Option<Result<Vec<Frame>, ProtocolError>> {
        let tref = TerminalRef {
            terminal_id: self.terminal_id,
            incarnation: self.published.incarnation,
        };
        if can_use_preencoded_wire(&self.published.grid, negotiated_caps) {
            return self.published.grid.frames_for_subscriber(
                tref,
                self.base_seq,
                self.force_snapshot,
                max_frame_payload,
                stream_id,
            );
        }
        let (_, mut msg) =
            self.published
                .grid
                .frame_for_subscriber(tref, self.base_seq, self.force_snapshot)?;
        downgrade_grid_message(&mut msg, negotiated_caps);
        Some(msg.to_frames(0, max_frame_payload, stream_id))
    }
}

struct ClientInboxState {
    subs: HashMap<TerminalId, ClientSub>,
    high_q: VecDeque<TerminalId>,
    normal_q: VecDeque<TerminalId>,
    low_q: VecDeque<TerminalId>,
    /// Dirty terminals waiting for their `effective_max_fps` pacing interval.
    /// Empty when idle (guaranteeing zero global scans or periodic timers when idle).
    throttled: HashMap<TerminalId, Instant>,
}

impl ClientInboxState {
    fn new() -> Self {
        Self {
            subs: HashMap::new(),
            high_q: VecDeque::new(),
            normal_q: VecDeque::new(),
            low_q: VecDeque::new(),
            throttled: HashMap::new(),
        }
    }

    fn dirty_queue_len(&self) -> usize {
        self.high_q.len() + self.normal_q.len() + self.low_q.len() + self.throttled.len()
    }

    fn enqueue_by_priority(&mut self, tid: TerminalId, prio: SubscriptionPriority) {
        match prio {
            SubscriptionPriority::High => self.high_q.push_back(tid),
            SubscriptionPriority::Normal => self.normal_q.push_back(tid),
            SubscriptionPriority::Low => self.low_q.push_back(tid),
            SubscriptionPriority::Paused => {}
        }
    }

    fn promote_due_throttled(&mut self, now: Instant) -> Option<Instant> {
        if self.throttled.is_empty() {
            return None;
        }
        let mut ready: Vec<TerminalId> = Vec::new();
        let mut earliest: Option<Instant> = None;
        for (&tid, &deadline) in &self.throttled {
            if deadline <= now {
                ready.push(tid);
            } else {
                earliest = Some(match earliest {
                    Some(prev) => prev.min(deadline),
                    None => deadline,
                });
            }
        }
        for tid in ready {
            self.throttled.remove(&tid);
            if let Some(sub) = self.subs.get_mut(&tid) {
                if sub.dirty && sub.priority != SubscriptionPriority::Paused && !sub.in_queue {
                    let prio = sub.priority;
                    sub.in_queue = true;
                    self.enqueue_by_priority(tid, prio);
                }
            }
        }
        earliest
    }
}

/// Per-client indexed dirty-terminal queue notified directly by subscribed [`TerminalHandle`]s.
///
/// Guarantees:
/// - O(1) coalescing per `(client, terminal_id)`: superseded dirty rows never grow queues.
/// - Strict priority ordering (`High` > `Normal` > `Low`) with round-robin fairness per tier.
/// - Zero wakeups and zero global scans when all subscribed terminals are idle.
pub struct ClientInbox {
    client_id: u64,
    notify: Notify,
    budget: Arc<StagingBudget>,
    client_staging_bytes: Arc<AtomicUsize>,
    state: Mutex<ClientInboxState>,
}

impl ClientInbox {
    pub fn new(client_id: u64, budget: Arc<StagingBudget>) -> Self {
        Self {
            client_id,
            notify: Notify::new(),
            budget,
            client_staging_bytes: Arc::new(AtomicUsize::new(0)),
            state: Mutex::new(ClientInboxState::new()),
        }
    }

    pub fn client_id(&self) -> u64 {
        self.client_id
    }

    pub fn client_staging_bytes(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.client_staging_bytes)
    }

    pub fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.notify.notified()
    }

    pub fn wake(&self) {
        self.notify.notify_one();
    }

    /// Called by [`TerminalHandle::publish_grid`] for each subscriber indexed on that terminal.
    /// Strictly O(1), non-blocking, and coalesces duplicate notifications.
    pub fn mark_terminal_dirty(&self, tid: TerminalId, urgent: bool) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(sub) = st.subs.get_mut(&tid) else {
            return;
        };
        if sub.priority == SubscriptionPriority::Paused {
            sub.dirty = true;
            sub.force_snapshot = true;
            self.budget.record_coalesced();
            return;
        }

        let was_dirty = sub.dirty;
        sub.dirty = true;
        sub.urgent |= urgent;

        if sub.in_queue {
            if was_dirty {
                self.budget.record_coalesced();
            }
            return;
        }

        let prio = sub.priority;
        let boosted = prio == SubscriptionPriority::High
            && sub.echo_boost_until.is_some_and(|t| Instant::now() < t);

        if st.throttled.contains_key(&tid) {
            if urgent || boosted {
                st.throttled.remove(&tid);
                if let Some(sub) = st.subs.get_mut(&tid) {
                    sub.in_queue = true;
                }
                st.enqueue_by_priority(tid, prio);
                self.budget.record_dirty_queue_len(st.dirty_queue_len());
                drop(st);
                self.notify.notify_one();
            } else {
                self.budget.record_coalesced();
            }
            return;
        }

        if let Some(sub) = st.subs.get_mut(&tid) {
            sub.in_queue = true;
        }
        st.enqueue_by_priority(tid, prio);
        self.budget.record_dirty_queue_len(st.dirty_queue_len());
        drop(st);
        self.notify.notify_one();
    }

    /// Insert or replace a subscription for `tid`.
    pub fn upsert_subscription(&self, tid: TerminalId, sub: ClientSub) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.throttled.remove(&tid);
        let should_enqueue = sub.dirty && sub.priority != SubscriptionPriority::Paused;
        let prio = sub.priority;
        let mut sub = sub;
        sub.in_queue = should_enqueue;
        st.subs.insert(tid, sub);
        if should_enqueue {
            st.enqueue_by_priority(tid, prio);
            self.budget.record_dirty_queue_len(st.dirty_queue_len());
            drop(st);
            self.notify.notify_one();
        }
    }

    /// Remove a subscription for `tid` and return its [`TerminalHandle`] if present.
    pub fn remove_subscription(&self, tid: TerminalId) -> Option<Arc<TerminalHandle>> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.throttled.remove(&tid);
        st.subs.remove(&tid).map(|s| Arc::clone(&s.handle))
    }

    /// Drain all subscriptions (on client disconnect) and return their handles for cleanup.
    pub fn drain_all(&self) -> Vec<Arc<TerminalHandle>> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.high_q.clear();
        st.normal_q.clear();
        st.low_q.clear();
        st.throttled.clear();
        st.subs
            .drain()
            .map(|(_, s)| Arc::clone(&s.handle))
            .collect()
    }

    /// Look up `(handle, explicit_read_only, effective_max_fps)` for an existing subscription.
    pub fn get_sub_meta(&self, tid: TerminalId) -> Option<(Arc<TerminalHandle>, bool, u16)> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.subs.get(&tid).map(|s| {
            (
                Arc::clone(&s.handle),
                s.explicit_read_only,
                s.effective_max_fps,
            )
        })
    }

    /// Update priority & FPS cap for an existing subscription.
    /// Returns `Some(effective_max_fps)` if the subscription exists.
    pub fn update_priority(
        &self,
        tid: TerminalId,
        new_priority: SubscriptionPriority,
        max_fps: u16,
    ) -> Option<u16> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (eff_fps, should_enqueue, prio) = {
            let sub = st.subs.get_mut(&tid)?;
            let was_paused = sub.priority == SubscriptionPriority::Paused;
            sub.priority = new_priority;
            if max_fps > 0 {
                sub.effective_max_fps = max_fps;
                sub.explicit_fps = true;
            }
            if was_paused && new_priority != SubscriptionPriority::Paused {
                sub.force_snapshot = true;
                sub.dirty = true;
                sub.urgent = true;
            }
            let enqueue =
                new_priority != SubscriptionPriority::Paused && sub.dirty && !sub.in_queue;
            if enqueue {
                sub.in_queue = true;
            }
            (sub.effective_max_fps, enqueue, new_priority)
        };
        st.throttled.remove(&tid);
        if should_enqueue {
            st.enqueue_by_priority(tid, prio);
            self.budget.record_dirty_queue_len(st.dirty_queue_len());
            drop(st);
            self.notify.notify_one();
        }
        Some(eff_fps)
    }

    /// Demote a previously owning `High`-priority subscription to `Normal` when another client
    /// explicitly takes over interactive ownership via `TAKE_OWNERSHIP`.
    pub fn demote_to_normal(&self, tid: TerminalId) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sub) = st.subs.get_mut(&tid) {
            if sub.priority == SubscriptionPriority::High {
                sub.priority = SubscriptionPriority::Normal;
                sub.echo_boost_until = None;
            }
        }
    }

    /// Mark a subscribed terminal as respawned so it immediately delivers a fresh `GRID_SNAPSHOT`.
    pub fn on_respawn(&self, tid: TerminalId, new_inc: Incarnation) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let enqueue = if let Some(sub) = st.subs.get_mut(&tid) {
            sub.incarnation = new_inc;
            sub.last_sent_seq = 0;
            sub.force_snapshot = true;
            sub.dirty = true;
            sub.urgent = true;
            if sub.priority != SubscriptionPriority::Paused && !sub.in_queue {
                sub.in_queue = true;
                Some(sub.priority)
            } else {
                None
            }
        } else {
            None
        };
        st.throttled.remove(&tid);
        if let Some(prio) = enqueue {
            st.enqueue_by_priority(tid, prio);
            self.budget.record_dirty_queue_len(st.dirty_queue_len());
            drop(st);
            self.notify.notify_one();
        }
    }

    /// Boost focused interactive terminal delivery immediately after user input is dispatched.
    pub fn boost_focused_input(&self, tid: TerminalId) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let boost_until = Instant::now() + ECHO_BOOST_WINDOW;
        let promote = if let Some(sub) = st.subs.get_mut(&tid) {
            if sub.priority == SubscriptionPriority::High {
                sub.echo_boost_until = Some(boost_until);
                sub.dirty && !sub.in_queue
            } else {
                false
            }
        } else {
            false
        };
        if promote {
            st.throttled.remove(&tid);
            if let Some(sub) = st.subs.get_mut(&tid) {
                sub.in_queue = true;
            }
            st.high_q.push_back(tid);
            drop(st);
            self.notify.notify_one();
        }
    }

    /// Encode an immediate atomic `GRID_SNAPSHOT` for `tid` (used by `SUBSCRIBE` initial snapshot
    /// and `RESYNC`) directly from cached row wire bytes (applying capability downgrade if needed)
    /// and advance `last_sent_seq` atomically.
    pub fn take_immediate_snapshot_frames(
        &self,
        tid: TerminalId,
        now: Instant,
        negotiated_caps: Capabilities,
        max_frame_payload: u32,
        stream_id: u32,
    ) -> Option<Result<Vec<Frame>, ProtocolError>> {
        let (published, tref) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let sub = st.subs.get_mut(&tid)?;
            let published = sub.handle.published_grid();
            sub.incarnation = published.incarnation;
            sub.last_sent_seq = published.grid.frame_seq;
            sub.last_sent_at = now;
            sub.force_snapshot = false;
            sub.dirty = false;
            sub.urgent = false;
            st.throttled.remove(&tid);
            let tref = TerminalRef {
                terminal_id: tid,
                incarnation: published.incarnation,
            };
            (published, tref)
        };
        if can_use_preencoded_wire(&published.grid, negotiated_caps) {
            return Some(
                published
                    .grid
                    .snapshot_frames(tref, max_frame_payload, stream_id),
            );
        }
        let mut msg = published.grid.snapshot_message(tref);
        downgrade_grid_message(&mut msg, negotiated_caps);
        Some(msg.to_frames(0, max_frame_payload, stream_id))
    }

    /// Check whether a `High`-priority visual frame is ready right now (for fragment interleaving).
    pub fn has_high_priority_ready(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        !st.high_q.is_empty()
    }

    /// Pop the next highest-priority due frame (`High` > `Normal` > `Low`) with round-robin
    /// fairness inside each tier.
    ///
    /// If `high_only` is true, only `High`-priority terminals are considered (used to interleave
    /// focused updates between fragments of a large background snapshot).
    pub fn pop_next_due(
        &self,
        now: Instant,
        laggard_resync_seq_gap: u64,
        high_only: bool,
    ) -> (Option<DueGridWork>, Option<Instant>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut earliest_throttled = st.promote_due_throttled(now);

        loop {
            let next_tid = if let Some(tid) = st.high_q.pop_front() {
                Some(tid)
            } else if high_only {
                None
            } else if let Some(tid) = st.normal_q.pop_front() {
                Some(tid)
            } else {
                st.low_q.pop_front()
            };

            let Some(tid) = next_tid else {
                return (None, earliest_throttled);
            };

            let Some(sub) = st.subs.get_mut(&tid) else {
                continue;
            };
            sub.in_queue = false;

            if sub.priority == SubscriptionPriority::Paused || !sub.dirty {
                continue;
            }

            let published = sub.handle.published_grid();
            let inc_changed = published.incarnation != sub.incarnation;
            let mut force_snap = sub.force_snapshot || inc_changed;
            let base_seq = if force_snap { 0 } else { sub.last_sent_seq };

            if !force_snap && published.grid.frame_seq == sub.last_sent_seq {
                sub.dirty = false;
                sub.urgent = false;
                continue;
            }

            let urgent_snap =
                force_snap || sub.urgent || base_seq == 0 || base_seq < published.grid.snapshot_seq;
            let boosted = sub.priority == SubscriptionPriority::High
                && sub.echo_boost_until.is_some_and(|t| now < t);

            // Honor explicit client FPS caps strictly; for server-managed (`max_fps == 0`)
            // background subscriptions, the shard actor already paces publication via
            // `ActiveBgTracker::adaptive_bg_interval`, avoiding double-throttling latency.
            if sub.explicit_fps && !urgent_snap && !boosted {
                let min_interval =
                    Duration::from_millis((1000 / u64::from(sub.effective_max_fps.max(1))).max(1));
                let next_due = sub.last_sent_at + min_interval;
                if now < next_due {
                    st.throttled.insert(tid, next_due);
                    earliest_throttled = Some(match earliest_throttled {
                        Some(prev) => prev.min(next_due),
                        None => next_due,
                    });
                    continue;
                }
            }

            let seq_gap = published.grid.frame_seq.saturating_sub(base_seq);
            let laggard_resync = !force_snap
                && base_seq > 0
                && base_seq >= published.grid.snapshot_seq
                && laggard_resync_seq_gap > 0
                && seq_gap >= laggard_resync_seq_gap;
            if laggard_resync {
                force_snap = true;
                self.budget.record_laggard_resync();
            }

            let prio = sub.priority;
            sub.incarnation = published.incarnation;
            sub.last_sent_seq = published.grid.frame_seq;
            sub.last_sent_at = now;
            sub.force_snapshot = false;
            sub.dirty = false;
            sub.urgent = false;

            return (
                Some(DueGridWork {
                    terminal_id: tid,
                    priority: prio,
                    published,
                    base_seq,
                    force_snapshot: force_snap,
                    laggard_resync,
                }),
                earliest_throttled,
            );
        }
    }

    /// Return the earliest deadline among FPS-throttled dirty terminals, or `None` when idle.
    pub fn next_throttled_deadline(&self) -> Option<Instant> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.throttled.values().copied().min()
    }
}

fn update_max(slot: &AtomicUsize, val: usize) {
    let mut cur = slot.load(Ordering::Relaxed);
    while val > cur {
        match slot.compare_exchange_weak(cur, val, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(actual) => cur = actual,
        }
    }
}
