use std::collections::{BTreeMap, HashMap};

use hexomux_proto::{
    Capabilities, Cell, CursorState, DirtyRow, GridRow, Message, ScreenKind, TerminalEvent,
    TerminalModes, TerminalRef, TerminalState,
};

/// Mode of the viewer session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewerMode {
    Replay {
        source: String,
    },
    Live {
        socket: String,
        connected: bool,
        server_name: String,
        negotiated_capabilities: Capabilities,
    },
}

/// Captured `HELLO` / `WELCOME` handshake summary (from fixture or live session).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandshakeSummary {
    pub negotiated_version: u16,
    pub negotiated_capabilities: Capabilities,
    pub max_frame_payload_len: u32,
    pub server_name: String,
}

/// Recorded ordered one-shot [`TerminalEvent`] with receive metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedEvent {
    pub event_seq: u64,
    pub timestamp_ms: u64,
    pub event: TerminalEvent,
}

/// Snapshot of a terminal grid ready for software presentation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GridPresentation {
    pub cols: u16,
    pub rows: u16,
    pub screen: ScreenKind,
    pub cursor: CursorState,
    pub modes: TerminalModes,
    pub title: String,
    pub scrollback_lines: u32,
    pub frame_seq: u64,
    pub base_seq: Option<u64>,
    pub rows_data: Vec<GridRow>,
    pub dirty_rows: Vec<u16>,
    /// Monotonic `frame_seq` when each row was last modified (used for exact GPU dirty-row batching).
    pub row_modified_seq: Vec<u64>,
    pub was_snapshot: bool,
}

impl GridPresentation {
    pub fn cell_at(&self, col: u16, row: u16) -> Option<&Cell> {
        self.rows_data
            .get(usize::from(row))
            .and_then(|r| r.cells.get(usize::from(col)))
    }

    pub fn is_dirty_row(&self, row: u16) -> bool {
        self.dirty_rows.contains(&row)
    }
}

/// Per-terminal state tracked by the viewer, including DEC mode 2026 synchronized redraw gating.
#[derive(Debug, Clone)]
pub struct TerminalBuffer {
    pub terminal_ref: TerminalRef,
    pub live: GridPresentation,
    committed: Option<GridPresentation>,
    sync_accumulated_dirty: Vec<u16>,
    pub sync_pending: bool,
    pub sync_buffered_frames: u32,
    pub last_update_ts_ms: u64,
    pub last_wire_frames: usize,
    pub last_was_fragmented: bool,
    pub lifecycle_state: TerminalState,
    pub hyperlinks: HashMap<u32, (String, Option<String>)>,
    pub events: Vec<RecordedEvent>,
    pub total_events_received: u64,
}

impl TerminalBuffer {
    const MAX_STORED_EVENTS: usize = 64;

    #[allow(clippy::too_many_arguments)]
    pub fn from_snapshot(
        terminal_ref: TerminalRef,
        frame_seq: u64,
        cols: u16,
        rows: u16,
        screen: ScreenKind,
        cursor: CursorState,
        modes: TerminalModes,
        title: String,
        scrollback_lines: u32,
        rows_data: Vec<GridRow>,
        timestamp_ms: u64,
        wire_frames: usize,
        was_fragmented: bool,
    ) -> Self {
        let dirty_rows: Vec<u16> = (0..rows).collect();
        let live = GridPresentation {
            cols,
            rows,
            screen,
            cursor,
            modes,
            title,
            scrollback_lines,
            frame_seq,
            base_seq: None,
            rows_data,
            dirty_rows,
            row_modified_seq: vec![frame_seq; usize::from(rows)],
            was_snapshot: true,
        };
        let sync_active = (modes.0 & TerminalModes::SYNCHRONIZED_OUTPUT) != 0;
        let committed = if sync_active {
            None
        } else {
            Some(live.clone())
        };
        Self {
            terminal_ref,
            live,
            committed,
            sync_accumulated_dirty: Vec::new(),
            sync_pending: false,
            sync_buffered_frames: u32::from(sync_active),
            last_update_ts_ms: timestamp_ms,
            last_wire_frames: wire_frames,
            last_was_fragmented: was_fragmented,
            lifecycle_state: TerminalState::Running,
            hyperlinks: HashMap::new(),
            events: Vec::new(),
            total_events_received: 0,
        }
    }

    /// Return the grid to present visually, optionally honoring DEC mode 2026 synchronized output.
    pub fn presented(&self, respect_sync_output: bool) -> &GridPresentation {
        if respect_sync_output && self.sync_pending {
            self.committed.as_ref().unwrap_or(&self.live)
        } else {
            &self.live
        }
    }

    pub fn is_sync_mode_on(&self) -> bool {
        (self.live.modes.0 & TerminalModes::SYNCHRONIZED_OUTPUT) != 0
    }

    #[allow(clippy::too_many_arguments)]
    pub fn apply_snapshot(
        &mut self,
        frame_seq: u64,
        cols: u16,
        rows: u16,
        screen: ScreenKind,
        cursor: CursorState,
        modes: TerminalModes,
        title: String,
        scrollback_lines: u32,
        rows_data: Vec<GridRow>,
        timestamp_ms: u64,
        wire_frames: usize,
        was_fragmented: bool,
    ) {
        let dirty_rows: Vec<u16> = (0..rows).collect();
        self.live = GridPresentation {
            cols,
            rows,
            screen,
            cursor,
            modes,
            title,
            scrollback_lines,
            frame_seq,
            base_seq: None,
            rows_data,
            dirty_rows,
            row_modified_seq: vec![frame_seq; usize::from(rows)],
            was_snapshot: true,
        };
        self.last_update_ts_ms = timestamp_ms;
        self.last_wire_frames = wire_frames;
        self.last_was_fragmented = was_fragmented;

        let sync_active = (modes.0 & TerminalModes::SYNCHRONIZED_OUTPUT) != 0;
        if sync_active {
            if self.committed.is_some() {
                self.sync_pending = true;
            }
            self.sync_buffered_frames = self.sync_buffered_frames.saturating_add(1);
            self.sync_accumulated_dirty = (0..rows).collect();
        } else {
            self.committed = Some(self.live.clone());
            self.sync_pending = false;
            self.sync_buffered_frames = 0;
            self.sync_accumulated_dirty.clear();
        }
    }

    /// Apply a `GridUpdate`. Returns `Err(expected_seq)` if `base_seq` does not match local `frame_seq`.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_update(
        &mut self,
        base_seq: u64,
        frame_seq: u64,
        cols: u16,
        rows: u16,
        screen: ScreenKind,
        cursor: CursorState,
        modes: TerminalModes,
        title: Option<String>,
        scrollback_lines: u32,
        dirty_rows: &[DirtyRow],
        timestamp_ms: u64,
        wire_frames: usize,
        was_fragmented: bool,
    ) -> Result<(), u64> {
        let seq_mismatch = self.live.frame_seq != base_seq;

        if self.live.cols != cols || self.live.rows != rows {
            self.live.rows_data = vec![GridRow::blank(cols); usize::from(rows)];
            self.live.row_modified_seq = vec![frame_seq; usize::from(rows)];
            self.live.cols = cols;
            self.live.rows = rows;
        }
        if self.live.row_modified_seq.len() != self.live.rows_data.len() {
            self.live
                .row_modified_seq
                .resize(self.live.rows_data.len(), frame_seq);
        }

        let mut dirty_indices = Vec::with_capacity(dirty_rows.len());
        for dr in dirty_rows {
            let idx = usize::from(dr.row_index);
            if idx < self.live.rows_data.len() {
                self.live.rows_data[idx] = dr.row.clone();
                self.live.row_modified_seq[idx] = frame_seq;
                dirty_indices.push(dr.row_index);
            }
        }
        dirty_indices.sort_unstable();
        dirty_indices.dedup();

        self.live.screen = screen;
        self.live.cursor = cursor;
        self.live.modes = modes;
        if let Some(t) = title {
            self.live.title = t;
        }
        self.live.scrollback_lines = scrollback_lines;
        self.live.base_seq = Some(base_seq);
        self.live.frame_seq = frame_seq;
        self.live.dirty_rows = dirty_indices.clone();
        self.live.was_snapshot = false;

        self.last_update_ts_ms = timestamp_ms;
        self.last_wire_frames = wire_frames;
        self.last_was_fragmented = was_fragmented;

        let sync_active = (modes.0 & TerminalModes::SYNCHRONIZED_OUTPUT) != 0;
        if sync_active {
            if self.committed.is_some() {
                self.sync_pending = true;
            }
            self.sync_buffered_frames = self.sync_buffered_frames.saturating_add(1);
            for idx in dirty_indices {
                if !self.sync_accumulated_dirty.contains(&idx) {
                    self.sync_accumulated_dirty.push(idx);
                }
            }
            self.sync_accumulated_dirty.sort_unstable();
        } else {
            // Merge any dirty rows accumulated during the synchronized redraw window so the
            // atomic release highlights every row modified across the sync batch.
            if !self.sync_accumulated_dirty.is_empty() {
                for &idx in &self.sync_accumulated_dirty {
                    if !self.live.dirty_rows.contains(&idx) {
                        self.live.dirty_rows.push(idx);
                    }
                }
                self.live.dirty_rows.sort_unstable();
                self.sync_accumulated_dirty.clear();
            }
            self.committed = Some(self.live.clone());
            self.sync_pending = false;
            self.sync_buffered_frames = 0;
        }

        if seq_mismatch {
            Err(self.live.frame_seq)
        } else {
            Ok(())
        }
    }

    pub fn apply_event(&mut self, event_seq: u64, event: TerminalEvent, timestamp_ms: u64) {
        if let TerminalEvent::HyperlinkDefine {
            hyperlink_id,
            ref uri,
            ref id_param,
        } = event
        {
            self.hyperlinks
                .insert(hyperlink_id, (uri.clone(), id_param.clone()));
        }
        self.events.push(RecordedEvent {
            event_seq,
            timestamp_ms,
            event,
        });
        if self.events.len() > Self::MAX_STORED_EVENTS {
            let drain = self.events.len() - Self::MAX_STORED_EVENTS;
            self.events.drain(0..drain);
        }
        self.total_events_received = self.total_events_received.saturating_add(1);
        self.last_update_ts_ms = timestamp_ms;
    }

    pub fn resolve_hyperlink(&self, hyperlink_id: u32) -> Option<&str> {
        if hyperlink_id == 0 {
            return None;
        }
        self.hyperlinks.get(&hyperlink_id).map(|(u, _)| u.as_str())
    }
}

/// One logical protocol message along the viewer timeline.
#[derive(Debug, Clone)]
pub struct TimelineEntry {
    pub index: usize,
    pub timestamp_ms: u64,
    pub wire_frames: usize,
    pub was_fragmented: bool,
    pub affected_terminal: Option<TerminalRef>,
    pub summary: String,
    pub message: Message,
}

impl TimelineEntry {
    pub fn build(
        index: usize,
        timestamp_ms: u64,
        wire_frames: usize,
        was_fragmented: bool,
        message: Message,
    ) -> Self {
        let (affected_terminal, summary) = summarize_message(&message);
        Self {
            index,
            timestamp_ms,
            wire_frames,
            was_fragmented,
            affected_terminal,
            summary,
            message,
        }
    }
}

fn summarize_message(msg: &Message) -> (Option<TerminalRef>, String) {
    match msg {
        Message::Hello { client_name, .. } => (None, format!("HELLO ({client_name})")),
        Message::Welcome {
            server_name,
            negotiated_version,
            ..
        } => (
            None,
            format!("WELCOME v{negotiated_version} ({server_name})"),
        ),
        Message::GridSnapshot {
            terminal_ref,
            frame_seq,
            cols,
            rows,
            screen,
            ..
        } => (
            Some(*terminal_ref),
            format!(
                "SNAP {}#{} seq={frame_seq} {cols}x{rows} {:?}",
                terminal_ref.terminal_id.0, terminal_ref.incarnation.0, screen
            ),
        ),
        Message::GridUpdate {
            terminal_ref,
            base_seq,
            frame_seq,
            dirty_rows,
            ..
        } => (
            Some(*terminal_ref),
            format!(
                "UPD {}#{} {base_seq}->{frame_seq} dirty={}",
                terminal_ref.terminal_id.0,
                terminal_ref.incarnation.0,
                dirty_rows.len()
            ),
        ),
        Message::TerminalEvent {
            terminal_ref,
            event_seq,
            event,
        } => (
            Some(*terminal_ref),
            format!(
                "EVT {}#{} #{event_seq} {}",
                terminal_ref.terminal_id.0,
                terminal_ref.incarnation.0,
                event_short_name(event)
            ),
        ),
        Message::TerminalStateChanged {
            terminal_ref,
            state,
        } => (
            Some(*terminal_ref),
            format!(
                "STATE {}#{} {:?}",
                terminal_ref.terminal_id.0, terminal_ref.incarnation.0, state
            ),
        ),
        other => (None, format!("{:?}", other.opcode())),
    }
}

pub fn event_short_name(ev: &TerminalEvent) -> &'static str {
    match ev {
        TerminalEvent::Bell => "Bell",
        TerminalEvent::ClipboardSet { .. } => "ClipboardSet",
        TerminalEvent::Progress { .. } => "Progress",
        TerminalEvent::HyperlinkDefine { .. } => "HyperlinkDefine",
        TerminalEvent::FocusChanged { .. } => "FocusChanged",
        TerminalEvent::MouseModeChanged { .. } => "MouseModeChanged",
    }
}

/// Complete replay / live state managed by the standalone viewer.
#[derive(Debug, Clone)]
pub struct ViewerState {
    pub mode: ViewerMode,
    pub timeline: Vec<TimelineEntry>,
    pub cursor_index: usize,
    pub terminals: BTreeMap<(u64, u64), TerminalBuffer>,
    pub focused_terminal: Option<TerminalRef>,
    pub handshake: Option<HandshakeSummary>,
    pub pending_resyncs: Vec<(TerminalRef, u64)>,
    pub total_messages_seen: u64,
    pub total_wire_frames_seen: u64,
    pub status_notice: Option<String>,
    /// Retained base snapshot for bounded live timelines.
    live_base_terminals: BTreeMap<(u64, u64), TerminalBuffer>,
    live_timeline_cap: usize,
}

impl ViewerState {
    const DEFAULT_LIVE_TIMELINE_CAP: usize = 2048;

    /// Construct a Replay session from decoded timeline entries, seeking to the first grid frame.
    pub fn new_replay(source: impl Into<String>, entries: Vec<TimelineEntry>) -> Self {
        let total_messages_seen = entries.len() as u64;
        let total_wire_frames_seen: u64 = entries.iter().map(|e| e.wire_frames as u64).sum();
        let initial_idx = entries
            .iter()
            .position(|e| {
                matches!(
                    e.message,
                    Message::GridSnapshot { .. } | Message::GridUpdate { .. }
                )
            })
            .unwrap_or(0);

        let mut state = Self {
            mode: ViewerMode::Replay {
                source: source.into(),
            },
            timeline: entries,
            cursor_index: 0,
            terminals: BTreeMap::new(),
            focused_terminal: None,
            handshake: None,
            pending_resyncs: Vec::new(),
            total_messages_seen,
            total_wire_frames_seen,
            status_notice: None,
            live_base_terminals: BTreeMap::new(),
            live_timeline_cap: usize::MAX,
        };
        if !state.timeline.is_empty() {
            state.seek_to(initial_idx);
        }
        state
    }

    /// Construct a Live session connected to a Wire Protocol v1 Unix socket.
    pub fn new_live(
        socket: impl Into<String>,
        server_name: impl Into<String>,
        negotiated_capabilities: Capabilities,
        max_frame_payload_len: u32,
    ) -> Self {
        let server = server_name.into();
        Self {
            mode: ViewerMode::Live {
                socket: socket.into(),
                connected: true,
                server_name: server.clone(),
                negotiated_capabilities,
            },
            timeline: Vec::new(),
            cursor_index: 0,
            terminals: BTreeMap::new(),
            focused_terminal: None,
            handshake: Some(HandshakeSummary {
                negotiated_version: hexomux_proto::PROTOCOL_VERSION_V1,
                negotiated_capabilities,
                max_frame_payload_len,
                server_name: server,
            }),
            pending_resyncs: Vec::new(),
            total_messages_seen: 0,
            total_wire_frames_seen: 0,
            status_notice: None,
            live_base_terminals: BTreeMap::new(),
            live_timeline_cap: Self::DEFAULT_LIVE_TIMELINE_CAP,
        }
    }

    pub fn is_live(&self) -> bool {
        matches!(self.mode, ViewerMode::Live { .. })
    }

    pub fn mark_disconnected(&mut self, reason: impl Into<String>) {
        if let ViewerMode::Live {
            ref mut connected, ..
        } = self.mode
        {
            *connected = false;
        }
        self.status_notice = Some(reason.into());
    }

    pub fn mark_reconnected(
        &mut self,
        server_name: impl Into<String>,
        negotiated_capabilities: Capabilities,
        max_frame_payload_len: u32,
    ) {
        let srv = server_name.into();
        if let ViewerMode::Live {
            ref mut connected,
            server_name: ref mut mode_srv,
            negotiated_capabilities: ref mut mode_caps,
            ..
        } = self.mode
        {
            *connected = true;
            *mode_srv = srv.clone();
            *mode_caps = negotiated_capabilities;
        }
        self.handshake = Some(HandshakeSummary {
            negotiated_version: hexomux_proto::PROTOCOL_VERSION_V1,
            negotiated_capabilities,
            max_frame_payload_len,
            server_name: srv,
        });
        self.pending_resyncs.clear();
        self.status_notice = Some("Reconnected to live Wire Protocol v1 socket".into());
    }

    /// Push a newly received live message into the timeline.
    ///
    /// When `follow_tail` is `true`, the message is immediately applied to active terminal buffers
    /// and `cursor_index` advances to the newest entry. When paused (`follow_tail == false`),
    /// the timeline records the incoming message without disturbing the currently inspected frame.
    pub fn push_live_message(
        &mut self,
        timestamp_ms: u64,
        wire_frames: usize,
        was_fragmented: bool,
        message: Message,
        follow_tail: bool,
    ) {
        self.total_messages_seen = self.total_messages_seen.saturating_add(1);
        self.total_wire_frames_seen = self
            .total_wire_frames_seen
            .saturating_add(wire_frames as u64);

        let entry_idx = self.timeline.len();
        let entry = TimelineEntry::build(
            entry_idx,
            timestamp_ms,
            wire_frames,
            was_fragmented,
            message,
        );
        self.timeline.push(entry);

        // Enforce bounded live memory by folding the oldest half into `live_base_terminals`.
        if self.timeline.len() > self.live_timeline_cap {
            let evict = self.live_timeline_cap / 2;
            let evicted: Vec<TimelineEntry> = self.timeline.drain(0..evict).collect();
            for e in &evicted {
                Self::apply_entry_to_map(
                    &mut self.live_base_terminals,
                    &mut self.handshake,
                    &mut self.focused_terminal,
                    &mut Vec::new(),
                    e,
                );
            }
            for (i, e) in self.timeline.iter_mut().enumerate() {
                e.index = i;
            }
            self.cursor_index = self.cursor_index.saturating_sub(evict);
        }

        if follow_tail {
            if let Some(last) = self.timeline.last().cloned() {
                let last_idx = self.timeline.len() - 1;
                if self.cursor_index + 1 == last_idx || self.timeline.len() == 1 {
                    Self::apply_entry_to_map(
                        &mut self.terminals,
                        &mut self.handshake,
                        &mut self.focused_terminal,
                        &mut self.pending_resyncs,
                        &last,
                    );
                    self.cursor_index = last_idx;
                } else {
                    self.seek_to(last_idx);
                }
            }
        }
    }

    /// Deterministically seek the viewer state to `target_idx` along the timeline.
    pub fn seek_to(&mut self, target_idx: usize) {
        if self.timeline.is_empty() {
            self.cursor_index = 0;
            return;
        }
        let clamped = target_idx.min(self.timeline.len() - 1);
        let prev_focus = self.focused_terminal;

        self.terminals = self.live_base_terminals.clone();
        self.focused_terminal = None;
        self.pending_resyncs.clear();

        for i in 0..=clamped {
            let entry = &self.timeline[i];
            Self::apply_entry_to_map(
                &mut self.terminals,
                &mut self.handshake,
                &mut self.focused_terminal,
                &mut self.pending_resyncs,
                entry,
            );
        }

        // Preserve user's focused terminal if it still exists at this timeline point.
        if let Some(pf) = prev_focus {
            if self
                .terminals
                .contains_key(&(pf.terminal_id.0, pf.incarnation.0))
            {
                self.focused_terminal = Some(pf);
            }
        }
        if self.focused_terminal.is_none() {
            self.focused_terminal = self.terminals.values().next().map(|b| b.terminal_ref);
        }
        self.cursor_index = clamped;
    }

    pub fn step_forward(&mut self) -> bool {
        if self.timeline.is_empty() || self.cursor_index + 1 >= self.timeline.len() {
            return false;
        }
        let next = self.cursor_index + 1;
        let entry = self.timeline[next].clone();
        Self::apply_entry_to_map(
            &mut self.terminals,
            &mut self.handshake,
            &mut self.focused_terminal,
            &mut self.pending_resyncs,
            &entry,
        );
        self.cursor_index = next;
        true
    }

    pub fn step_backward(&mut self) -> bool {
        if self.timeline.is_empty() || self.cursor_index == 0 {
            return false;
        }
        self.seek_to(self.cursor_index - 1);
        true
    }

    pub fn seek_first(&mut self) {
        if !self.timeline.is_empty() {
            self.seek_to(0);
        }
    }

    pub fn seek_last(&mut self) {
        if !self.timeline.is_empty() {
            self.seek_to(self.timeline.len() - 1);
        }
    }

    pub fn ordered_terminals(&self) -> Vec<&TerminalBuffer> {
        self.terminals.values().collect()
    }

    pub fn terminal_count(&self) -> usize {
        self.terminals.len()
    }

    pub fn focused_buffer(&self) -> Option<&TerminalBuffer> {
        self.focused_terminal
            .and_then(|t| self.terminals.get(&(t.terminal_id.0, t.incarnation.0)))
            .or_else(|| self.terminals.values().next())
    }

    pub fn select_terminal(&mut self, tref: TerminalRef) {
        if self
            .terminals
            .contains_key(&(tref.terminal_id.0, tref.incarnation.0))
        {
            self.focused_terminal = Some(tref);
        }
    }

    pub fn cycle_focus(&mut self, reverse: bool) {
        let keys: Vec<TerminalRef> = self.terminals.values().map(|b| b.terminal_ref).collect();
        if keys.is_empty() {
            return;
        }
        let cur = self
            .focused_terminal
            .and_then(|f| keys.iter().position(|k| *k == f))
            .unwrap_or(0);
        let next = if reverse {
            if cur == 0 {
                keys.len() - 1
            } else {
                cur - 1
            }
        } else {
            (cur + 1) % keys.len()
        };
        self.focused_terminal = Some(keys[next]);
    }

    pub fn current_entry(&self) -> Option<&TimelineEntry> {
        self.timeline.get(self.cursor_index)
    }

    fn apply_entry_to_map(
        terminals: &mut BTreeMap<(u64, u64), TerminalBuffer>,
        handshake: &mut Option<HandshakeSummary>,
        focused_terminal: &mut Option<TerminalRef>,
        pending_resyncs: &mut Vec<(TerminalRef, u64)>,
        entry: &TimelineEntry,
    ) {
        match &entry.message {
            Message::Welcome {
                negotiated_version,
                negotiated_capabilities,
                max_frame_payload_len,
                server_name,
                ..
            } => {
                *handshake = Some(HandshakeSummary {
                    negotiated_version: *negotiated_version,
                    negotiated_capabilities: *negotiated_capabilities,
                    max_frame_payload_len: *max_frame_payload_len,
                    server_name: server_name.clone(),
                });
            }
            Message::GridSnapshot {
                terminal_ref,
                frame_seq,
                cols,
                rows,
                screen,
                cursor,
                modes,
                title,
                scrollback_lines,
                rows_data,
            } => {
                let key = (terminal_ref.terminal_id.0, terminal_ref.incarnation.0);
                if let Some(buf) = terminals.get_mut(&key) {
                    buf.apply_snapshot(
                        *frame_seq,
                        *cols,
                        *rows,
                        *screen,
                        *cursor,
                        *modes,
                        title.clone(),
                        *scrollback_lines,
                        rows_data.clone(),
                        entry.timestamp_ms,
                        entry.wire_frames,
                        entry.was_fragmented,
                    );
                } else {
                    let buf = TerminalBuffer::from_snapshot(
                        *terminal_ref,
                        *frame_seq,
                        *cols,
                        *rows,
                        *screen,
                        *cursor,
                        *modes,
                        title.clone(),
                        *scrollback_lines,
                        rows_data.clone(),
                        entry.timestamp_ms,
                        entry.wire_frames,
                        entry.was_fragmented,
                    );
                    terminals.insert(key, buf);
                }
                if focused_terminal.is_none() {
                    *focused_terminal = Some(*terminal_ref);
                }
            }
            Message::GridUpdate {
                terminal_ref,
                base_seq,
                frame_seq,
                cols,
                rows,
                screen,
                cursor,
                modes,
                title,
                scrollback_lines,
                dirty_rows,
            } => {
                let key = (terminal_ref.terminal_id.0, terminal_ref.incarnation.0);
                if let Some(buf) = terminals.get_mut(&key) {
                    if let Err(last_seq) = buf.apply_update(
                        *base_seq,
                        *frame_seq,
                        *cols,
                        *rows,
                        *screen,
                        *cursor,
                        *modes,
                        title.clone(),
                        *scrollback_lines,
                        dirty_rows,
                        entry.timestamp_ms,
                        entry.wire_frames,
                        entry.was_fragmented,
                    ) {
                        pending_resyncs.push((*terminal_ref, last_seq));
                    }
                } else {
                    // Received an update before any snapshot; construct a base grid and request resync.
                    let mut rows_data = vec![GridRow::blank(*cols); usize::from(*rows)];
                    for dr in dirty_rows {
                        if let Some(slot) = rows_data.get_mut(usize::from(dr.row_index)) {
                            *slot = dr.row.clone();
                        }
                    }
                    let buf = TerminalBuffer::from_snapshot(
                        *terminal_ref,
                        *frame_seq,
                        *cols,
                        *rows,
                        *screen,
                        *cursor,
                        *modes,
                        title.clone().unwrap_or_default(),
                        *scrollback_lines,
                        rows_data,
                        entry.timestamp_ms,
                        entry.wire_frames,
                        entry.was_fragmented,
                    );
                    terminals.insert(key, buf);
                    pending_resyncs.push((*terminal_ref, 0));
                }
                if focused_terminal.is_none() {
                    *focused_terminal = Some(*terminal_ref);
                }
            }
            Message::TerminalEvent {
                terminal_ref,
                event_seq,
                event,
            } => {
                let key = (terminal_ref.terminal_id.0, terminal_ref.incarnation.0);
                if let Some(buf) = terminals.get_mut(&key) {
                    buf.apply_event(*event_seq, event.clone(), entry.timestamp_ms);
                }
            }
            Message::TerminalStateChanged {
                terminal_ref,
                state,
            } => {
                let key = (terminal_ref.terminal_id.0, terminal_ref.incarnation.0);
                if let Some(buf) = terminals.get_mut(&key) {
                    buf.lifecycle_state = *state;
                }
            }
            _ => {}
        }
    }
}
