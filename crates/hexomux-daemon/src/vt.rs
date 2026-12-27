use std::collections::HashMap;
use std::sync::Arc;

use ghostty_vt::focus::Event as FocusEvent;
use ghostty_vt::key::{
    Action, Encoder as KeyEncoder, Event as KeyEvent, Key, KittyKeyFlags, Mods, OptionAsAlt,
};
use ghostty_vt::mouse::{
    Action as MouseAction, Button as GhosttyMouseButton, Encoder as MouseEncoder,
    EncoderSize as MouseEncoderSize, Event as MouseEvent, Position as MousePosition,
};
use ghostty_vt::render::{CellIterator, CursorVisualStyle, Dirty, RowIterator};
use ghostty_vt::screen::{CellContentTag, CellWide, Screen, TrackedGridRef};
use ghostty_vt::style::{Id as StyleId, PaletteIndex, RgbColor, StyleColor, Underline};
use ghostty_vt::terminal::{
    ClipboardLocation, Mode as TermMode, Point, PointCoordinate, PointSpace,
    ProgressState as GhosttyProgressState, ScrollViewport,
};
use ghostty_vt::{Event as VtEvent, RenderState, Terminal, TerminalOptions};

use hexomux_proto::{
    Cell, CellAttrs, CellContent, CellStyle, CellWidth, ClipboardTarget, Color, CursorShape,
    CursorState, DirtyRow, Frame, GridRow, KeyCode, KeyEventKind, Message, Modifiers, MouseButton,
    MouseEventKind, MouseTrackingMode, ProgressState, ProtocolError, RowFlags, ScreenKind,
    ScrollbackAnchor, ScrollbackPageFlags, TerminalEvent, TerminalModes, TerminalRef,
    MAX_GRAPHEME_BYTES, MAX_HYPERLINK_URI_LEN, MAX_PASTE_LEN, MAX_TITLE_LEN,
};

/// Default per-terminal scrollback memory cap (16 MiB) paired with a 10,000-line cap.
pub const DEFAULT_MAX_SCROLLBACK_BYTES: usize = 16 * 1024 * 1024;
pub const DEFAULT_MAX_SCROLLBACK_LINES: usize = 10_000;

/// Maximum OSC 8 `id=` parameter byte length per Wire Protocol v1.
const MAX_HYPERLINK_ID_PARAM_LEN: usize = 256;
/// Maximum retained entries in the per-terminal hyperlink intern table.
const MAX_HYPERLINK_TABLE_ENTRIES: usize = 4096;
/// Maximum buffered bytes inside the streaming OSC 8 parameter observer.
const MAX_OSC8_OBSERVE_BUF: usize = 4096;

/// Canonical snapshot of a terminal's visible viewport state, decoupled from `!Send` `ghostty-vt`
/// handles so subscribers can read frames lock-free across tasks.
#[derive(Debug, Clone)]
pub struct CanonicalGrid {
    pub cols: u16,
    pub rows: u16,
    pub screen: ScreenKind,
    pub cursor: CursorState,
    pub modes: TerminalModes,
    pub title: String,
    pub scrollback_lines: u32,
    /// Pre-encoded Protocol v1 wire bytes for each row (shared across subscribers with zero cloning,
    /// ~3 KiB per 80x24 terminal instead of ~92 KiB of unpacked `Cell` vectors).
    pub row_wire: Vec<Arc<[u8]>>,
    pub row_seq: Vec<u64>,
    pub frame_seq: u64,
    /// Minimum `frame_seq` at which a full `GRID_SNAPSHOT` became mandatory (resize, screen switch,
    /// initial frame, or respawn). Any subscriber with `last_sent_seq < snapshot_seq` receives a
    /// full atomic `GRID_SNAPSHOT`.
    pub snapshot_seq: u64,
    pub title_seq: u64,
    /// True if any cell in the current viewport carries a non-zero OSC 8 `hyperlink_id`.
    pub has_hyperlinks: bool,
}

impl CanonicalGrid {
    pub fn blank(cols: u16, rows: u16) -> Self {
        let count = usize::from(rows);
        let blank_row = GridRow::blank(cols);
        let blank_wire: Arc<[u8]> = blank_row.encode_wire_bytes(cols).unwrap_or_default().into();
        Self {
            cols,
            rows,
            screen: ScreenKind::Normal,
            cursor: CursorState {
                col: 0,
                row: 0,
                visible: true,
                shape: CursorShape::Block,
                blinking: false,
            },
            modes: TerminalModes(TerminalModes::AUTO_WRAP),
            title: String::new(),
            scrollback_lines: 0,
            row_wire: vec![blank_wire; count],
            row_seq: vec![1; count],
            frame_seq: 1,
            snapshot_seq: 1,
            title_seq: 1,
            has_hyperlinks: false,
        }
    }

    /// Decode a single row from its cached wire representation into a [`GridRow`].
    pub fn decode_row(&self, idx: usize) -> Option<GridRow> {
        let wire = self.row_wire.get(idx)?;
        GridRow::decode_wire_bytes(self.cols, wire).ok()
    }

    /// Encode a full atomic `GRID_SNAPSHOT` directly into wire frames using cached row wire bytes
    /// (zero `GridRow` / `Cell` cloning).
    pub fn snapshot_frames(
        &self,
        terminal_ref: TerminalRef,
        max_frame_payload: u32,
        stream_id: u32,
    ) -> Result<Vec<Frame>, ProtocolError> {
        Message::encode_grid_snapshot_preencoded_frames(
            terminal_ref,
            self.frame_seq,
            self.cols,
            self.rows,
            self.screen,
            self.cursor,
            self.modes,
            &self.title,
            self.scrollback_lines,
            &self.row_wire,
            max_frame_payload,
            stream_id,
        )
    }

    /// Encode either an atomic `GRID_SNAPSHOT` or a coalesced dirty-row `GRID_UPDATE` directly
    /// into wire frames using cached row wire bytes (zero `GridRow` / `Cell` cloning).
    pub fn frames_for_subscriber(
        &self,
        terminal_ref: TerminalRef,
        base_seq: u64,
        force_snapshot: bool,
        max_frame_payload: u32,
        stream_id: u32,
    ) -> Option<Result<Vec<Frame>, ProtocolError>> {
        if force_snapshot
            || base_seq == 0
            || base_seq < self.snapshot_seq
            || base_seq > self.frame_seq
        {
            return Some(self.snapshot_frames(terminal_ref, max_frame_payload, stream_id));
        }
        if base_seq == self.frame_seq {
            return None;
        }

        let mut dirty_rows: Vec<(u16, &[u8])> = Vec::new();
        for (idx, wire) in self.row_wire.iter().enumerate() {
            if self.row_seq.get(idx).copied().unwrap_or(0) > base_seq {
                dirty_rows.push((idx as u16, wire.as_ref()));
            }
        }

        let title = if self.title_seq > base_seq {
            Some(self.title.as_str())
        } else {
            None
        };

        Some(Message::encode_grid_update_preencoded_frames(
            terminal_ref,
            base_seq,
            self.frame_seq,
            self.cols,
            self.rows,
            self.screen,
            self.cursor,
            self.modes,
            title,
            self.scrollback_lines,
            &dirty_rows,
            max_frame_payload,
            stream_id,
        ))
    }

    /// Build a full atomic `GRID_SNAPSHOT` message for this canonical state.
    pub fn snapshot_message(&self, terminal_ref: TerminalRef) -> Message {
        let rows_data = self
            .row_wire
            .iter()
            .map(|w| {
                GridRow::decode_wire_bytes(self.cols, w)
                    .unwrap_or_else(|_| GridRow::blank(self.cols))
            })
            .collect();
        Message::GridSnapshot {
            terminal_ref,
            frame_seq: self.frame_seq,
            cols: self.cols,
            rows: self.rows,
            screen: self.screen,
            cursor: self.cursor,
            modes: self.modes,
            title: self.title.clone(),
            scrollback_lines: self.scrollback_lines,
            rows_data,
        }
    }

    /// Build either an atomic `GRID_SNAPSHOT` or a coalesced dirty-row `GRID_UPDATE` for a
    /// subscriber whose last delivered sequence number for this incarnation is `base_seq`.
    ///
    /// Returns `None` if the subscriber is already caught up (`base_seq >= frame_seq` and
    /// `!force_snapshot`).
    pub fn frame_for_subscriber(
        &self,
        terminal_ref: TerminalRef,
        base_seq: u64,
        force_snapshot: bool,
    ) -> Option<(u64, Message)> {
        if force_snapshot
            || base_seq == 0
            || base_seq < self.snapshot_seq
            || base_seq > self.frame_seq
        {
            return Some((self.frame_seq, self.snapshot_message(terminal_ref)));
        }
        if base_seq == self.frame_seq {
            return None;
        }

        let mut dirty_rows = Vec::new();
        for (idx, wire) in self.row_wire.iter().enumerate() {
            if self.row_seq.get(idx).copied().unwrap_or(0) > base_seq {
                let row = GridRow::decode_wire_bytes(self.cols, wire)
                    .unwrap_or_else(|_| GridRow::blank(self.cols));
                dirty_rows.push(DirtyRow {
                    row_index: idx as u16,
                    row,
                });
            }
        }

        let title = if self.title_seq > base_seq {
            Some(self.title.clone())
        } else {
            None
        };

        Some((
            self.frame_seq,
            Message::GridUpdate {
                terminal_ref,
                base_seq,
                frame_seq: self.frame_seq,
                cols: self.cols,
                rows: self.rows,
                screen: self.screen,
                cursor: self.cursor,
                modes: self.modes,
                title,
                scrollback_lines: self.scrollback_lines,
                dirty_rows,
            },
        ))
    }
}

/// Bounded streaming observer capturing OSC 8 `id=` parameters for URIs across chunk boundaries.
#[derive(Debug, Default)]
struct Osc8Observer {
    state: Osc8State,
    buf: Vec<u8>,
    id_by_uri: HashMap<String, Option<String>>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Osc8State {
    #[default]
    Ground,
    SawEsc,
    InOsc,
    InOscEsc,
}

impl Osc8Observer {
    fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            match self.state {
                Osc8State::Ground => {
                    if b == 0x1b {
                        self.state = Osc8State::SawEsc;
                    }
                }
                Osc8State::SawEsc => {
                    if b == b']' {
                        self.buf.clear();
                        self.state = Osc8State::InOsc;
                    } else if b == 0x1b {
                        self.state = Osc8State::SawEsc;
                    } else {
                        self.state = Osc8State::Ground;
                    }
                }
                Osc8State::InOsc => {
                    if b == 0x07 {
                        self.finish_osc();
                        self.state = Osc8State::Ground;
                    } else if b == 0x1b {
                        self.state = Osc8State::InOscEsc;
                    } else if self.buf.len() < MAX_OSC8_OBSERVE_BUF {
                        self.buf.push(b);
                    }
                }
                Osc8State::InOscEsc => {
                    if b == b'\\' {
                        self.finish_osc();
                        self.state = Osc8State::Ground;
                    } else if b == b']' {
                        self.buf.clear();
                        self.state = Osc8State::InOsc;
                    } else {
                        self.buf.clear();
                        self.state = Osc8State::Ground;
                    }
                }
            }
        }
    }

    fn finish_osc(&mut self) {
        if let Some(rest) = self.buf.strip_prefix(b"8;") {
            if let Some(semi) = rest.iter().position(|&b| b == b';') {
                let params = &rest[..semi];
                let uri_bytes = &rest[semi + 1..];
                if !uri_bytes.is_empty() {
                    if let Ok(uri_str) = std::str::from_utf8(uri_bytes) {
                        let uri = truncate_utf8(uri_str, MAX_HYPERLINK_URI_LEN);
                        let id_param = parse_osc8_id_param(params);
                        if self.id_by_uri.len() >= MAX_HYPERLINK_TABLE_ENTRIES / 4 {
                            self.id_by_uri.clear();
                        }
                        self.id_by_uri.insert(uri, id_param);
                    }
                }
            }
        }
        self.buf.clear();
    }

    fn id_param_for(&self, uri: &str) -> Option<String> {
        self.id_by_uri.get(uri).cloned().flatten()
    }
}

fn parse_osc8_id_param(params: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(params).ok()?;
    for part in text.split(':') {
        if let Some(val) = part.strip_prefix("id=") {
            if !val.is_empty() {
                return Some(truncate_utf8(val, MAX_HYPERLINK_ID_PARAM_LEN));
            }
        }
    }
    None
}

/// Bounded per-terminal OSC 8 hyperlink intern table assigning monotonic non-zero `u32` IDs.
#[derive(Debug)]
struct HyperlinkTable {
    by_key: HashMap<(String, Option<String>), u32>,
    next_id: u32,
}

impl Default for HyperlinkTable {
    fn default() -> Self {
        Self {
            by_key: HashMap::new(),
            next_id: 1,
        }
    }
}

impl HyperlinkTable {
    fn intern(
        &mut self,
        uri: String,
        id_param: Option<String>,
        out_events: Option<&mut Vec<TerminalEvent>>,
    ) -> u32 {
        let uri = truncate_utf8(&uri, MAX_HYPERLINK_URI_LEN);
        if uri.is_empty() {
            return 0;
        }
        let id_param = id_param
            .filter(|s| !s.is_empty())
            .map(|s| truncate_utf8(&s, MAX_HYPERLINK_ID_PARAM_LEN));
        let key = (uri.clone(), id_param.clone());
        if let Some(&existing) = self.by_key.get(&key) {
            return existing;
        }
        if self.by_key.len() >= MAX_HYPERLINK_TABLE_ENTRIES {
            self.by_key.clear();
        }
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.by_key.insert(key, id);
        if let Some(events) = out_events {
            events.push(TerminalEvent::HyperlinkDefine {
                hyperlink_id: id,
                uri,
                id_param,
            });
        }
        id
    }
}

/// Side effects produced by feeding a chunk of PTY bytes into [`VtEngine`].
#[derive(Debug, Default)]
pub struct VtStepOutput {
    /// Query replies (DSR, DA, DECRQM, etc.) that must be written back to the PTY master.
    pub pty_replies: Vec<Vec<u8>>,
    /// Ordered one-shot terminal events produced by this chunk (never replayed on resync).
    pub events: Vec<TerminalEvent>,
    /// Latest terminal title reported via OSC 0 / OSC 2 in this chunk, if any.
    pub title_changed: Option<String>,
    /// Latest working directory reported via OSC 7 / OSC 9;9 / OSC 1337 in this chunk, if any.
    pub pwd_changed: Option<String>,
    /// Whether the visible grid, cursor, modes, title, or scrollback count changed.
    pub grid_changed: bool,
    /// Whether DEC mode 2026 synchronized output is currently holding publication.
    pub sync_held: bool,
}

/// `!Send` per-terminal VT engine backed by `libghostty-vt`.
///
/// Lives exclusively on its assigned Tokio `LocalSet` shard thread.
pub struct VtEngine {
    term: Terminal,
    render_state: RenderState,
    row_iter: RowIterator,
    cell_iter: CellIterator,
    sb_render_state: RenderState,
    sb_row_iter: RowIterator,
    sb_cell_iter: CellIterator,
    key_encoder: KeyEncoder,
    mouse_encoder: MouseEncoder,
    grid: CanonicalGrid,
    render_held: bool,
    grapheme_scratch: String,
    row_scratch: GridRow,
    uri_scratch: Vec<u8>,
    osc8_observer: Osc8Observer,
    hyperlinks: HyperlinkTable,
    // Mouse & focus state
    last_mouse_mode: (MouseTrackingMode, bool),
    mouse_any_button_pressed: bool,
    cell_width_px: u16,
    cell_height_px: u16,
    focused: Option<bool>,
    // Stable scrollback line anchor & truncation tracking
    history_epoch: u64,
    earliest_line_id: u64,
    next_line_id: u64,
    truncated_lines: u64,
    tail_pin: Option<(TrackedGridRef, u64)>,
    primary_cols_at_last_sync: u16,
}

impl VtEngine {
    pub fn new(cols: u16, rows: u16) -> Result<Self, String> {
        Self::with_scrollback_limits(
            cols,
            rows,
            DEFAULT_MAX_SCROLLBACK_BYTES,
            Some(DEFAULT_MAX_SCROLLBACK_LINES),
        )
    }

    pub fn with_scrollback_limits(
        cols: u16,
        rows: u16,
        max_scrollback_bytes: usize,
        max_scrollback_lines: Option<usize>,
    ) -> Result<Self, String> {
        let mut term = Terminal::new(TerminalOptions {
            cols,
            rows,
            max_scrollback: max_scrollback_bytes,
        })
        .map_err(|e| format!("ghostty Terminal::new failed: {e}"))?;

        let _ = term.set_scrollback_max_lines(max_scrollback_lines);
        // Enable mode 2027 (Unicode grapheme clustering) by default so ZWJ emoji and combining
        // sequences cluster natively out of the box (apps can still toggle via CSI ? 2027 l/h).
        let _ = term.set_mode(TermMode::GRAPHEME_CLUSTER, true);

        let render_state =
            RenderState::new().map_err(|e| format!("ghostty RenderState::new failed: {e}"))?;
        let row_iter =
            RowIterator::new().map_err(|e| format!("ghostty RowIterator::new failed: {e}"))?;
        let cell_iter =
            CellIterator::new().map_err(|e| format!("ghostty CellIterator::new failed: {e}"))?;
        let sb_render_state =
            RenderState::new().map_err(|e| format!("ghostty sb RenderState::new failed: {e}"))?;
        let sb_row_iter =
            RowIterator::new().map_err(|e| format!("ghostty sb RowIterator::new failed: {e}"))?;
        let sb_cell_iter =
            CellIterator::new().map_err(|e| format!("ghostty sb CellIterator::new failed: {e}"))?;
        let key_encoder =
            KeyEncoder::new().map_err(|e| format!("ghostty KeyEncoder::new failed: {e}"))?;
        let mouse_encoder =
            MouseEncoder::new().map_err(|e| format!("ghostty MouseEncoder::new failed: {e}"))?;

        let mut engine = Self {
            term,
            render_state,
            row_iter,
            cell_iter,
            sb_render_state,
            sb_row_iter,
            sb_cell_iter,
            key_encoder,
            mouse_encoder,
            grid: CanonicalGrid::blank(cols, rows),
            render_held: false,
            grapheme_scratch: String::with_capacity(64),
            row_scratch: GridRow {
                flags: RowFlags::NONE,
                cells: Vec::with_capacity(usize::from(cols)),
            },
            uri_scratch: Vec::with_capacity(256),
            osc8_observer: Osc8Observer::default(),
            hyperlinks: HyperlinkTable::default(),
            last_mouse_mode: (MouseTrackingMode::Off, false),
            mouse_any_button_pressed: false,
            cell_width_px: 10,
            cell_height_px: 20,
            focused: None,
            history_epoch: 1,
            earliest_line_id: 1,
            next_line_id: 1,
            truncated_lines: 0,
            tail_pin: None,
            primary_cols_at_last_sync: cols,
        };
        let mut init_events = Vec::new();
        engine.sync_grid(true, &mut init_events)?;
        Ok(engine)
    }

    pub fn grid(&self) -> &CanonicalGrid {
        &self.grid
    }

    pub fn is_sync_held(&self) -> bool {
        self.render_held
    }

    pub fn is_focused(&self) -> bool {
        self.focused == Some(true)
    }

    /// Feed raw PTY output bytes into `libghostty-vt` without materializing [`CanonicalGrid`].
    ///
    /// Preserves 100% of scrollback, stable anchors, VT state, ordered terminal events, and
    /// immediate PTY query replies (`DSR`/`DA`/`DECRQM`) while allowing background/paused terminals
    /// to coalesce expensive cell extraction.
    pub fn feed_bytes(&mut self, bytes: &[u8]) -> VtStepOutput {
        self.osc8_observer.feed(bytes);
        self.term.vt_write(bytes);

        let mut out = VtStepOutput::default();
        for ev in self.term.events() {
            match ev {
                VtEvent::PtyWrite(reply) => {
                    if !reply.is_empty() {
                        out.pty_replies.push(reply);
                    }
                }
                VtEvent::RenderHold(held) => {
                    self.render_held = held;
                }
                VtEvent::Bell => {
                    out.events.push(TerminalEvent::Bell);
                }
                VtEvent::ClipboardWrite(cw) => {
                    let target = map_clipboard_location(cw.location);
                    let data = extract_clipboard_payload(&cw.contents);
                    if data.len() <= MAX_PASTE_LEN {
                        out.events
                            .push(TerminalEvent::ClipboardSet { target, data });
                    }
                }
                VtEvent::ProgressReport { state, progress } => {
                    let mapped_state = map_progress_state(state);
                    let percent = match mapped_state {
                        ProgressState::Hidden => 0,
                        _ => progress.unwrap_or(0).min(100),
                    };
                    out.events.push(TerminalEvent::Progress {
                        state: mapped_state,
                        percent,
                    });
                }
                VtEvent::TitleChanged(raw_title) => {
                    out.title_changed = Some(truncate_utf8(&raw_title, MAX_TITLE_LEN));
                }
                VtEvent::PwdChanged(raw_pwd) => {
                    if let Some(parsed) = crate::proc_info::parse_osc7_cwd(&raw_pwd) {
                        out.pwd_changed = Some(parsed);
                    }
                }
                VtEvent::DesktopNotification { .. } => {}
            }
        }

        // Emit one-shot MouseModeChanged event if effective mouse tracking or SGR mode changed.
        let mouse_mode = extract_mouse_mode(&self.term);
        if mouse_mode != self.last_mouse_mode {
            self.last_mouse_mode = mouse_mode;
            out.events.push(TerminalEvent::MouseModeChanged {
                tracking: mouse_mode.0,
                sgr_encoding: mouse_mode.1,
            });
        }

        // Update stable primary-screen scrollback line anchors and truncation counters.
        self.update_scrollback_tracking(false);

        // Also check the mode flag directly in case 2026 was toggled in the same chunk.
        self.render_held = self.term.mode(TermMode::SYNC_OUTPUT).unwrap_or(false);
        out.sync_held = self.render_held;
        out
    }

    /// Materialize the canonical grid from `libghostty-vt` right now, returning
    /// `(grid_changed, hyperlink_events)`.
    pub fn sync_grid_now(
        &mut self,
        force_snapshot: bool,
    ) -> Result<(bool, Vec<TerminalEvent>), String> {
        let mut events = Vec::new();
        let changed = self.sync_grid(force_snapshot, &mut events)?;
        Ok((changed, events))
    }

    /// Feed raw PTY output bytes into `libghostty-vt` and immediately update the canonical grid,
    /// scrollback line anchors, and one-shot terminal events.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<VtStepOutput, String> {
        let mut out = self.feed_bytes(bytes);
        if !out.sync_held {
            out.grid_changed = self.sync_grid(false, &mut out.events)?;
        }
        Ok(out)
    }

    /// Force-flush the canonical grid even if synchronized output was held (safety timeout).
    pub fn force_flush(&mut self) -> Result<(bool, Vec<TerminalEvent>), String> {
        self.render_held = false;
        let mut events = Vec::new();
        let changed = self.sync_grid(false, &mut events)?;
        Ok((changed, events))
    }

    /// Resize the VT terminal grid and immediately produce a full atomic snapshot frame.
    pub fn resize(
        &mut self,
        cols: u16,
        rows: u16,
        cell_width_px: u16,
        cell_height_px: u16,
    ) -> Result<(bool, Vec<TerminalEvent>), String> {
        let old_cols = self.grid.cols;
        if cell_width_px > 0 {
            self.cell_width_px = cell_width_px;
        }
        if cell_height_px > 0 {
            self.cell_height_px = cell_height_px;
        }
        self.term
            .resize(
                cols,
                rows,
                u32::from(cell_width_px),
                u32::from(cell_height_px),
            )
            .map_err(|e| format!("ghostty resize failed: {e}"))?;

        let cols_changed = cols != old_cols;
        self.update_scrollback_tracking(cols_changed);

        let mut events = Vec::new();
        let changed = self.sync_grid(true, &mut events)?;
        Ok((changed, events))
    }

    /// Answer an on-demand `SCROLLBACK_GET` query with stable line anchors and explicit
    /// truncation metadata without mutating live viewport state or firing redraws.
    pub fn query_scrollback(
        &mut self,
        terminal_ref: TerminalRef,
        anchor: ScrollbackAnchor,
        limit: u16,
        include_hyperlinks: bool,
    ) -> Result<Message, String> {
        let screen = self
            .term
            .active_screen()
            .map_err(|e| format!("ghostty active_screen failed: {e}"))?;
        let cols = self.grid.cols;
        let mut flags_bits = 0u16;
        if self.truncated_lines > 0 {
            flags_bits |= ScrollbackPageFlags::HISTORY_TRUNCATED;
        }

        if screen == Screen::Alternate {
            flags_bits |= ScrollbackPageFlags::ALT_SCREEN_ACTIVE;
            return Ok(Message::ScrollbackPage {
                terminal_ref,
                total_lines: 0,
                offset_from_bottom: 0,
                history_epoch: self.history_epoch,
                earliest_line_id: self.earliest_line_id,
                first_line_id: 0,
                truncated_lines: self.truncated_lines,
                flags: ScrollbackPageFlags(flags_bits),
                cols,
                rows: Vec::new(),
            });
        }

        self.update_scrollback_tracking(false);
        let total_u64 = self.next_line_id.saturating_sub(self.earliest_line_id);
        let total = total_u64 as usize;
        let limit_usize = usize::from(limit);

        let (start_idx, end_idx, anchor_evicted) = match anchor {
            ScrollbackAnchor::OffsetFromBottom(offset) => {
                let off = offset as usize;
                if off >= total {
                    let evicted = self.truncated_lines > 0 && off > 0;
                    (0, 0, evicted)
                } else {
                    let end = total - off;
                    let start = end.saturating_sub(limit_usize);
                    (start, end, false)
                }
            }
            ScrollbackAnchor::BeforeLineId(line_id) => {
                if line_id <= self.earliest_line_id {
                    let evicted = line_id < self.earliest_line_id
                        || (line_id == self.earliest_line_id && self.truncated_lines > 0);
                    (0, 0, evicted)
                } else {
                    let clamped_end_id = line_id.min(self.next_line_id);
                    let end = (clamped_end_id - self.earliest_line_id) as usize;
                    let start = end.saturating_sub(limit_usize);
                    (start, end, false)
                }
            }
            ScrollbackAnchor::FromLineId(line_id) => {
                if line_id < self.earliest_line_id {
                    let end = limit_usize.min(total);
                    (0, end, true)
                } else if line_id >= self.next_line_id {
                    (total, total, false)
                } else {
                    let start = (line_id - self.earliest_line_id) as usize;
                    let end = (start + limit_usize).min(total);
                    (start, end, false)
                }
            }
        };

        if anchor_evicted {
            flags_bits |= ScrollbackPageFlags::ANCHOR_EVICTED;
        }

        let count = end_idx.saturating_sub(start_idx);
        let mut extracted_rows = Vec::with_capacity(count);
        if count > 0 {
            let extract_res = self.extract_history_range(
                start_idx,
                count,
                cols,
                include_hyperlinks,
                &mut extracted_rows,
            );
            // Always restore the terminal viewport to Bottom (active area), even on error.
            self.term.scroll_viewport(ScrollViewport::Bottom);
            extract_res?;
        }

        if start_idx > 0 && !extracted_rows.is_empty() {
            flags_bits |= ScrollbackPageFlags::HAS_MORE_OLDER;
        }

        let first_line_id = if extracted_rows.is_empty() {
            0
        } else {
            self.earliest_line_id + (start_idx as u64)
        };
        let offset_from_bottom = if extracted_rows.is_empty() {
            match anchor {
                ScrollbackAnchor::OffsetFromBottom(off) => off,
                _ => 0,
            }
        } else {
            total.saturating_sub(end_idx).min(u32::MAX as usize) as u32
        };

        Ok(Message::ScrollbackPage {
            terminal_ref,
            total_lines: total.min(u32::MAX as usize) as u32,
            offset_from_bottom,
            history_epoch: self.history_epoch,
            earliest_line_id: self.earliest_line_id,
            first_line_id,
            truncated_lines: self.truncated_lines,
            flags: ScrollbackPageFlags(flags_bits),
            cols,
            rows: extracted_rows,
        })
    }

    fn extract_history_range(
        &mut self,
        start_idx: usize,
        count: usize,
        cols: u16,
        include_hyperlinks: bool,
        out_rows: &mut Vec<GridRow>,
    ) -> Result<(), String> {
        let viewport_rows = usize::from(self.grid.rows).max(1);
        let mut cur = start_idx;
        let target_end = start_idx + count;

        while cur < target_end {
            self.term.scroll_viewport(ScrollViewport::Row(cur));
            let snap = self
                .sb_render_state
                .update(&self.term)
                .map_err(|e| format!("ghostty sb render_state.update failed: {e}"))?;
            let remaining = target_end - cur;
            let to_take = remaining.min(viewport_rows);
            let mut taken = 0usize;

            {
                let mut ri = self
                    .sb_row_iter
                    .update(&snap)
                    .map_err(|e| format!("ghostty sb rows.update failed: {e}"))?;
                while taken < to_take {
                    let Some(row) = ri.next() else {
                        break;
                    };
                    let mut grid_row = extract_row(
                        row,
                        &mut self.sb_cell_iter,
                        cols,
                        &mut self.grapheme_scratch,
                        &self.term,
                        PointSpace::Viewport,
                        taken as u32,
                        include_hyperlinks,
                        &self.osc8_observer,
                        &mut self.hyperlinks,
                        &mut self.uri_scratch,
                        None,
                    )?;
                    if !include_hyperlinks {
                        for cell in &mut grid_row.cells {
                            cell.style.hyperlink_id = 0;
                        }
                    }
                    out_rows.push(grid_row);
                    taken += 1;
                }
            }
            let _ = snap.clean();
            if taken == 0 {
                break;
            }
            cur += taken;
        }
        Ok(())
    }

    fn update_scrollback_tracking(&mut self, force_new_epoch: bool) {
        if self.term.active_screen() != Ok(Screen::Primary) {
            return;
        }
        let cur_cols = self.term.cols().unwrap_or(self.grid.cols);
        let new_count = self.term.scrollback_rows().unwrap_or(0) as u64;

        if force_new_epoch || cur_cols != self.primary_cols_at_last_sync {
            self.primary_cols_at_last_sync = cur_cols;
            self.history_epoch = self.history_epoch.saturating_add(1);
            self.earliest_line_id = self.next_line_id;
            self.next_line_id = self.earliest_line_id.saturating_add(new_count);
            self.repin_scrollback_tail(new_count);
            return;
        }

        let old_count = self.next_line_id.saturating_sub(self.earliest_line_id);
        if new_count == 0 {
            if old_count > 0 {
                self.truncated_lines = self.truncated_lines.saturating_add(old_count);
                self.earliest_line_id = self.next_line_id;
                self.history_epoch = self.history_epoch.saturating_add(1);
            }
            self.tail_pin = None;
            return;
        }

        let pin_resolved =
            self.tail_pin
                .as_ref()
                .and_then(|(pin, pin_id)| match pin.point(PointSpace::History) {
                    Ok(Some(pt)) => Some((u64::from(pt.y), *pin_id)),
                    _ => None,
                });

        if let Some((pin_y, pin_id)) = pin_resolved {
            if pin_y < new_count && pin_id > pin_y {
                let new_earliest = pin_id - pin_y;
                if new_earliest > self.earliest_line_id {
                    self.truncated_lines = self
                        .truncated_lines
                        .saturating_add(new_earliest - self.earliest_line_id);
                }
                self.earliest_line_id = new_earliest;
                self.next_line_id = new_earliest.saturating_add(new_count);
            } else {
                self.truncated_lines = self.truncated_lines.saturating_add(old_count);
                self.earliest_line_id = self.next_line_id;
                self.next_line_id = self.earliest_line_id.saturating_add(new_count);
            }
        } else if old_count == 0 {
            self.next_line_id = self.earliest_line_id.saturating_add(new_count);
        } else {
            // Prior tail pin was evicted (massive burst, clear scrollback, or vertical pull-out).
            self.truncated_lines = self.truncated_lines.saturating_add(old_count);
            self.earliest_line_id = self.next_line_id;
            self.next_line_id = self.earliest_line_id.saturating_add(new_count);
        }

        self.repin_scrollback_tail(new_count);
    }

    fn repin_scrollback_tail(&mut self, new_count: u64) {
        if new_count == 0 {
            self.tail_pin = None;
            return;
        }
        let tail_y = (new_count - 1).min(u64::from(u32::MAX)) as u32;
        let tail_id = self.next_line_id.saturating_sub(1);
        let point = Point::History(PointCoordinate { x: 0, y: tail_y });
        if let Some((ref mut existing_pin, ref mut existing_id)) = self.tail_pin {
            if existing_pin.set(&mut self.term, point).is_ok() {
                *existing_id = tail_id;
                return;
            }
        }
        self.tail_pin = self
            .term
            .track_grid_ref(point)
            .ok()
            .map(|pin| (pin, tail_id));
    }

    /// Format paste bytes, applying bracketed-paste framing and breakout sanitization when active.
    pub fn format_paste(&self, data: &[u8]) -> Vec<u8> {
        let bracketed = self.term.mode(TermMode::BRACKETED_PASTE).unwrap_or(false);
        if !bracketed {
            return data.to_vec();
        }
        // Strip embedded `\x1b[200~` and `\x1b[201~` sequences to prevent bracketed-paste breakout.
        let mut out = Vec::with_capacity(data.len() + 12);
        out.extend_from_slice(b"\x1b[200~");
        let start_seq = b"\x1b[200~";
        let end_seq = b"\x1b[201~";
        let mut i = 0;
        while i < data.len() {
            if data[i..].starts_with(end_seq) {
                i += end_seq.len();
            } else if data[i..].starts_with(start_seq) {
                i += start_seq.len();
            } else {
                out.push(data[i]);
                i += 1;
            }
        }
        out.extend_from_slice(end_seq);
        out
    }

    /// Encode a protocol `INPUT_KEY` event according to the terminal's active keyboard modes
    /// (cleanly downgrading to legacy xterm encoding when `allow_kitty_keyboard` is `false`).
    pub fn encode_key(
        &mut self,
        key: KeyCode,
        modifiers: Modifiers,
        event_kind: KeyEventKind,
        allow_kitty_keyboard: bool,
    ) -> Result<Vec<u8>, String> {
        // Legacy fallback for Null.
        if let KeyCode::Null = key {
            return if event_kind == KeyEventKind::Release {
                Ok(Vec::new())
            } else {
                Ok(vec![0u8])
            };
        }

        self.key_encoder.set_options_from_terminal(&self.term);
        if !allow_kitty_keyboard {
            self.key_encoder.set_kitty_flags(KittyKeyFlags::empty());
        }
        // On macOS, libghostty-vt resets macos_option_as_alt to False in set_options_from_terminal;
        // protocol Modifiers::ALT explicitly represents Alt/Meta Escape-prefix semantics.
        self.key_encoder.set_macos_option_as_alt(OptionAsAlt::True);
        let mut ev = KeyEvent::new().map_err(|e| format!("ghostty KeyEvent::new failed: {e}"))?;
        ev.set_action(match event_kind {
            KeyEventKind::Press => Action::Press,
            KeyEventKind::Repeat => Action::Repeat,
            KeyEventKind::Release => Action::Release,
        });

        let mut mods = map_modifiers(modifiers);
        let has_ctrl_or_alt = mods.intersects(Mods::CTRL | Mods::ALT | Mods::SUPER);

        let mut utf8_buf = [0u8; 4];
        match key {
            KeyCode::Char(ch) => {
                // Never pass C0/DEL control bytes into ghostty's set_utf8.
                if (ch as u32) < 0x20 || ch == '\x7f' {
                    if event_kind == KeyEventKind::Release {
                        return Ok(Vec::new());
                    }
                    let mut bytes = Vec::new();
                    if mods.contains(Mods::ALT) {
                        bytes.push(0x1b);
                    }
                    bytes.push(ch as u8);
                    return Ok(bytes);
                }

                if let Some((gkey, unshifted, implied_shift)) = char_to_ghostty_key(ch) {
                    if implied_shift {
                        mods |= Mods::SHIFT;
                    }
                    ev.set_mods(mods);
                    ev.set_key(gkey);
                    ev.set_unshifted_codepoint(unshifted);
                    if has_ctrl_or_alt {
                        // Let ghostty derive Ctrl/Alt/Super control or CSI-u sequences from key + mods + unshifted_codepoint.
                        ev.set_utf8::<&str>(None);
                    } else {
                        if mods.contains(Mods::SHIFT) {
                            ev.set_consumed_mods(Mods::SHIFT);
                        }
                        let text = ch.encode_utf8(&mut utf8_buf);
                        ev.set_utf8(Some(text));
                    }
                } else if allow_kitty_keyboard
                    && self
                        .term
                        .kitty_keyboard_flags()
                        .is_ok_and(|f| !f.is_empty())
                {
                    ev.set_mods(mods);
                    ev.set_key(Key::Unidentified);
                    ev.set_unshifted_codepoint(ch);
                    if has_ctrl_or_alt {
                        ev.set_utf8::<&str>(None);
                    } else {
                        let text = ch.encode_utf8(&mut utf8_buf);
                        ev.set_utf8(Some(text));
                    }
                } else {
                    if event_kind == KeyEventKind::Release {
                        return Ok(Vec::new());
                    }
                    let mut bytes = Vec::new();
                    if mods.contains(Mods::ALT) {
                        bytes.push(0x1b);
                    }
                    bytes.extend_from_slice(ch.encode_utf8(&mut utf8_buf).as_bytes());
                    return Ok(bytes);
                }
            }
            other => {
                ev.set_mods(mods);
                if let Some(gkey) = map_special_key(other) {
                    ev.set_key(gkey);
                } else {
                    return Ok(Vec::new());
                }
            }
        }

        let mut out = Vec::new();
        self.key_encoder
            .encode_to_vec(&ev, &mut out)
            .map_err(|e| format!("ghostty key encode failed: {e}"))?;
        Ok(out)
    }

    /// Encode a negotiated `INPUT_MOUSE` event according to the terminal's active mouse tracking
    /// and encoding modes (producing zero bytes when mouse reporting is off).
    pub fn encode_mouse(
        &mut self,
        kind: MouseEventKind,
        button: MouseButton,
        col: u16,
        row: u16,
        modifiers: Modifiers,
    ) -> Result<Vec<u8>, String> {
        if !self.term.is_mouse_tracking().unwrap_or(false) {
            return Ok(Vec::new());
        }

        let (action, gbutton, any_pressed_now, next_any_pressed) = match kind {
            MouseEventKind::Press => (MouseAction::Press, map_mouse_button(button), true, true),
            MouseEventKind::Release => (
                MouseAction::Release,
                map_mouse_button(button),
                self.mouse_any_button_pressed,
                false,
            ),
            MouseEventKind::Move => {
                let mapped = map_mouse_button(button);
                let held = self.mouse_any_button_pressed || mapped.is_some();
                (
                    MouseAction::Motion,
                    mapped,
                    held,
                    self.mouse_any_button_pressed,
                )
            }
            MouseEventKind::ScrollUp => (
                MouseAction::Press,
                Some(GhosttyMouseButton::Four),
                self.mouse_any_button_pressed,
                self.mouse_any_button_pressed,
            ),
            MouseEventKind::ScrollDown => (
                MouseAction::Press,
                Some(GhosttyMouseButton::Five),
                self.mouse_any_button_pressed,
                self.mouse_any_button_pressed,
            ),
            MouseEventKind::ScrollLeft => (
                MouseAction::Press,
                Some(GhosttyMouseButton::Six),
                self.mouse_any_button_pressed,
                self.mouse_any_button_pressed,
            ),
            MouseEventKind::ScrollRight => (
                MouseAction::Press,
                Some(GhosttyMouseButton::Seven),
                self.mouse_any_button_pressed,
                self.mouse_any_button_pressed,
            ),
        };

        self.mouse_encoder.set_options_from_terminal(&self.term);
        let cw = u32::from(self.cell_width_px.max(1));
        let ch = u32::from(self.cell_height_px.max(1));
        self.mouse_encoder.set_size(MouseEncoderSize {
            screen_width: u32::from(self.grid.cols.max(1)) * cw,
            screen_height: u32::from(self.grid.rows.max(1)) * ch,
            cell_width: cw,
            cell_height: ch,
            padding_top: 0,
            padding_bottom: 0,
            padding_right: 0,
            padding_left: 0,
        });
        self.mouse_encoder.set_any_button_pressed(any_pressed_now);
        self.mouse_encoder.set_track_last_cell(false);

        let clamped_col = col.min(self.grid.cols.saturating_sub(1));
        let clamped_row = row.min(self.grid.rows.saturating_sub(1));
        let pos = MousePosition {
            x: (f32::from(clamped_col) + 0.5) * (cw as f32),
            y: (f32::from(clamped_row) + 0.5) * (ch as f32),
        };

        let mut ev =
            MouseEvent::new().map_err(|e| format!("ghostty MouseEvent::new failed: {e}"))?;
        ev.set_action(action)
            .set_button(gbutton)
            .set_mods(map_modifiers(modifiers))
            .set_position(pos);

        let mut out = Vec::new();
        self.mouse_encoder
            .encode_to_vec(&ev, &mut out)
            .map_err(|e| format!("ghostty mouse encode failed: {e}"))?;
        self.mouse_any_button_pressed = next_any_pressed;
        Ok(out)
    }

    /// Encode a negotiated `INPUT_FOCUS` event (emitting `\x1b[I`/`\x1b[O` only when DEC mode 1004
    /// focus reporting is enabled) and produce a one-shot `FocusChanged` event on transitions.
    pub fn encode_focus(&mut self, focused: bool) -> (Vec<u8>, Option<TerminalEvent>) {
        let pty_bytes = if self.term.mode(TermMode::FOCUS_EVENT).unwrap_or(false) {
            let mut buf = [0u8; 8];
            let ev = if focused {
                FocusEvent::Gained
            } else {
                FocusEvent::Lost
            };
            match ev.encode(&mut buf) {
                Ok(n) => buf[..n].to_vec(),
                Err(_) => Vec::new(),
            }
        } else {
            Vec::new()
        };

        let changed_ev = if self.focused != Some(focused) {
            self.focused = Some(focused);
            Some(TerminalEvent::FocusChanged { focused })
        } else {
            None
        };
        (pty_bytes, changed_ev)
    }

    /// Synchronize `self.grid` from `self.term` via `self.render_state`.
    fn sync_grid(
        &mut self,
        force_snapshot: bool,
        out_events: &mut Vec<TerminalEvent>,
    ) -> Result<bool, String> {
        let snap = self
            .render_state
            .update(&self.term)
            .map_err(|e| format!("ghostty render_state.update failed: {e}"))?;

        let dirty = snap
            .dirty()
            .map_err(|e| format!("ghostty snapshot.dirty failed: {e}"))?;
        let cols = snap
            .cols()
            .map_err(|e| format!("ghostty snapshot.cols failed: {e}"))?;
        let rows = snap
            .rows()
            .map_err(|e| format!("ghostty snapshot.rows failed: {e}"))?;
        let screen = match self
            .term
            .active_screen()
            .map_err(|e| format!("ghostty active_screen failed: {e}"))?
        {
            Screen::Primary => ScreenKind::Normal,
            Screen::Alternate => ScreenKind::Alternate,
        };
        let cursor = extract_cursor(&snap)?;
        let modes = extract_modes(&self.term, screen);
        let title = truncate_utf8(self.term.title().unwrap_or(""), MAX_TITLE_LEN);
        let scrollback_lines = self
            .term
            .scrollback_rows()
            .unwrap_or(0)
            .min(u32::MAX as usize) as u32;

        let dims_changed = cols != self.grid.cols || rows != self.grid.rows;
        let screen_changed = screen != self.grid.screen;
        let must_snapshot = force_snapshot || dims_changed || screen_changed;
        let title_changed = title != self.grid.title;
        let meta_changed = cursor != self.grid.cursor
            || modes != self.grid.modes
            || title_changed
            || scrollback_lines != self.grid.scrollback_lines;

        if !must_snapshot && dirty == Dirty::Clean && !meta_changed {
            return Ok(false);
        }

        let next_seq = self.grid.frame_seq.saturating_add(1);
        let row_count = usize::from(rows);

        if must_snapshot {
            let mut new_wire = Vec::with_capacity(row_count);
            {
                let mut ri = self
                    .row_iter
                    .update(&snap)
                    .map_err(|e| format!("ghostty rows.update failed: {e}"))?;
                let mut y = 0u32;
                let mut any_links = false;
                while let Some(row) = ri.next() {
                    let row_linked = extract_row_into(
                        row,
                        &mut self.cell_iter,
                        cols,
                        &mut self.grapheme_scratch,
                        &self.term,
                        PointSpace::Active,
                        y,
                        true,
                        &self.osc8_observer,
                        &mut self.hyperlinks,
                        &mut self.uri_scratch,
                        Some(out_events),
                        &mut self.row_scratch,
                    )?;
                    any_links |= row_linked;
                    let wire: Arc<[u8]> = self
                        .row_scratch
                        .encode_wire_bytes(cols)
                        .map_err(|e| format!("row wire encode failed: {e}"))?
                        .into();
                    new_wire.push(wire);
                    y += 1;
                }
                self.grid.has_hyperlinks = any_links;
            }
            if new_wire.len() < row_count {
                let blank = GridRow::blank(cols);
                let blank_wire: Arc<[u8]> = blank
                    .encode_wire_bytes(cols)
                    .map_err(|e| format!("blank wire encode failed: {e}"))?
                    .into();
                while new_wire.len() < row_count {
                    new_wire.push(Arc::clone(&blank_wire));
                }
            }
            new_wire.truncate(row_count);

            self.grid.cols = cols;
            self.grid.rows = rows;
            self.grid.row_wire = new_wire;
            self.grid.row_seq = vec![next_seq; row_count];
            self.grid.snapshot_seq = next_seq;
        } else if dirty == Dirty::Full {
            let mut ri = self
                .row_iter
                .update(&snap)
                .map_err(|e| format!("ghostty rows.update failed: {e}"))?;
            let mut y = 0usize;
            let mut any_links = false;
            while let Some(row) = ri.next() {
                if y < self.grid.row_wire.len() {
                    let row_linked = extract_row_into(
                        row,
                        &mut self.cell_iter,
                        cols,
                        &mut self.grapheme_scratch,
                        &self.term,
                        PointSpace::Active,
                        y as u32,
                        true,
                        &self.osc8_observer,
                        &mut self.hyperlinks,
                        &mut self.uri_scratch,
                        Some(out_events),
                        &mut self.row_scratch,
                    )?;
                    any_links |= row_linked;
                    let wire = self
                        .row_scratch
                        .encode_wire_bytes(cols)
                        .map_err(|e| format!("row wire encode failed: {e}"))?;
                    if self.grid.row_wire[y].as_ref() != wire.as_slice() {
                        self.grid.row_wire[y] = wire.into();
                        self.grid.row_seq[y] = next_seq;
                    }
                }
                y += 1;
            }
            self.grid.has_hyperlinks = any_links;
        } else if dirty == Dirty::Partial {
            let mut ri = self
                .row_iter
                .update(&snap)
                .map_err(|e| format!("ghostty rows.update failed: {e}"))?;
            while let Some((y, row)) = ri.next_dirty() {
                let idx = usize::from(y);
                if idx < self.grid.row_wire.len() {
                    let row_linked = extract_row_into(
                        row,
                        &mut self.cell_iter,
                        cols,
                        &mut self.grapheme_scratch,
                        &self.term,
                        PointSpace::Active,
                        u32::from(y),
                        true,
                        &self.osc8_observer,
                        &mut self.hyperlinks,
                        &mut self.uri_scratch,
                        Some(out_events),
                        &mut self.row_scratch,
                    )?;
                    if row_linked {
                        self.grid.has_hyperlinks = true;
                    }
                    let wire = self
                        .row_scratch
                        .encode_wire_bytes(cols)
                        .map_err(|e| format!("row wire encode failed: {e}"))?;
                    if self.grid.row_wire[idx].as_ref() != wire.as_slice() {
                        self.grid.row_wire[idx] = wire.into();
                        self.grid.row_seq[idx] = next_seq;
                    }
                }
            }
        }

        snap.clean()
            .map_err(|e| format!("ghostty snapshot.clean failed: {e}"))?;

        self.grid.screen = screen;
        self.grid.cursor = cursor;
        self.grid.modes = modes;
        if title_changed {
            self.grid.title = title;
            self.grid.title_seq = next_seq;
        }
        self.grid.scrollback_lines = scrollback_lines;
        self.grid.frame_seq = next_seq;
        Ok(true)
    }
}

#[allow(clippy::too_many_arguments)]
fn extract_row(
    row: &ghostty_vt::render::RowIteration<'_>,
    cell_iter: &mut CellIterator,
    cols: u16,
    grapheme_scratch: &mut String,
    term: &Terminal,
    point_space: PointSpace,
    row_y: u32,
    extract_hyperlinks: bool,
    osc8_observer: &Osc8Observer,
    hyperlinks: &mut HyperlinkTable,
    uri_scratch: &mut Vec<u8>,
    out_events: Option<&mut Vec<TerminalEvent>>,
) -> Result<GridRow, String> {
    let mut out_row = GridRow {
        flags: RowFlags::NONE,
        cells: Vec::with_capacity(usize::from(cols)),
    };
    let _ = extract_row_into(
        row,
        cell_iter,
        cols,
        grapheme_scratch,
        term,
        point_space,
        row_y,
        extract_hyperlinks,
        osc8_observer,
        hyperlinks,
        uri_scratch,
        out_events,
        &mut out_row,
    )?;
    Ok(out_row)
}

#[allow(clippy::too_many_arguments)]
fn extract_row_into(
    row: &ghostty_vt::render::RowIteration<'_>,
    cell_iter: &mut CellIterator,
    cols: u16,
    grapheme_scratch: &mut String,
    term: &Terminal,
    point_space: PointSpace,
    row_y: u32,
    extract_hyperlinks: bool,
    osc8_observer: &Osc8Observer,
    hyperlinks: &mut HyperlinkTable,
    uri_scratch: &mut Vec<u8>,
    mut out_events: Option<&mut Vec<TerminalEvent>>,
    out_row: &mut GridRow,
) -> Result<bool, String> {
    let raw_row = row
        .raw_row()
        .map_err(|e| format!("ghostty raw_row failed: {e}"))?;
    let mut flags_bits = 0u8;
    if raw_row.is_wrapped().unwrap_or(false) {
        flags_bits |= RowFlags::WRAPPED;
    }
    let row_has_links = extract_hyperlinks && raw_row.has_hyperlink().unwrap_or(false);
    let row_styled = raw_row.is_styled().unwrap_or(true);
    let row_grapheme = raw_row.has_grapheme_cluster().unwrap_or(true);

    let target = usize::from(cols);
    out_row.flags = RowFlags(flags_bits);
    let cells = &mut out_row.cells;
    cells.clear();
    if cells.capacity() < target {
        cells.reserve(target - cells.capacity());
    }
    let mut ci = cell_iter
        .update(row)
        .map_err(|e| format!("ghostty cells.update failed: {e}"))?;

    let mut found_link = false;
    if !row_styled && !row_grapheme && !row_has_links {
        // Fast path for unstyled, non-grapheme, non-hyperlink rows (plain logs, prompts, ASCII):
        // avoids wide(), has_styling(), style(), and content_tag() FFI calls on ASCII cells.
        while let Some(cell) = ci.next() {
            let raw = cell
                .raw_cell()
                .map_err(|e| format!("ghostty raw_cell failed: {e}"))?;
            let cp = raw.codepoint().unwrap_or(0);
            if cp > 0 && cp < 0x80 {
                cells.push(Cell {
                    content: CellContent::Char(cp as u8 as char),
                    width: CellWidth::Normal,
                    style: CellStyle::default(),
                });
                continue;
            }

            let width = match raw.wide().unwrap_or(CellWide::Narrow) {
                CellWide::Narrow => CellWidth::Normal,
                CellWide::Wide => CellWidth::Wide,
                CellWide::SpacerTail => CellWidth::SpacerTail,
                CellWide::SpacerHead => CellWidth::SpacerHead,
            };
            let mut style = CellStyle::default();
            let content = if cp != 0 {
                char::from_u32(cp).map_or(CellContent::Empty, CellContent::Char)
            } else {
                match raw.content_tag().unwrap_or(CellContentTag::Codepoint) {
                    CellContentTag::BgColorPalette => {
                        if let Ok(PaletteIndex(idx)) = raw.bg_color_palette() {
                            style.bg = Color::Indexed(idx);
                        }
                        CellContent::Empty
                    }
                    CellContentTag::BgColorRgb => {
                        if let Ok(RgbColor { r, g, b }) = raw.bg_color_rgb() {
                            style.bg = Color::Rgb(r, g, b);
                        }
                        CellContent::Empty
                    }
                    CellContentTag::Codepoint | CellContentTag::CodepointGrapheme => {
                        CellContent::Empty
                    }
                }
            };
            cells.push(Cell {
                content,
                width,
                style,
            });
        }
    } else {
        let mut cached_style: Option<(StyleId, CellStyle)> = None;
        let mut col_x = 0u16;
        while let Some(cell) = ci.next() {
            let raw = cell
                .raw_cell()
                .map_err(|e| format!("ghostty raw_cell failed: {e}"))?;

            let mut style = if row_styled {
                match raw.style_id() {
                    Ok(sid) => {
                        if let Some((prev_sid, prev_st)) = cached_style {
                            if prev_sid == sid {
                                prev_st
                            } else {
                                let mapped = if cell.has_styling().unwrap_or(false) {
                                    cell.style().map(map_style).unwrap_or_default()
                                } else {
                                    CellStyle::default()
                                };
                                cached_style = Some((sid, mapped));
                                mapped
                            }
                        } else {
                            let mapped = if cell.has_styling().unwrap_or(false) {
                                cell.style().map(map_style).unwrap_or_default()
                            } else {
                                CellStyle::default()
                            };
                            cached_style = Some((sid, mapped));
                            mapped
                        }
                    }
                    Err(_) => {
                        if cell.has_styling().unwrap_or(false) {
                            cell.style().map(map_style).unwrap_or_default()
                        } else {
                            CellStyle::default()
                        }
                    }
                }
            } else {
                CellStyle::default()
            };

            if row_has_links && raw.has_hyperlink().unwrap_or(false) {
                if let Some(uri) =
                    read_cell_hyperlink_uri(term, point_space, col_x, row_y, uri_scratch)
                {
                    let id_param = osc8_observer.id_param_for(&uri);
                    style.hyperlink_id =
                        hyperlinks.intern(uri, id_param, out_events.as_deref_mut());
                    if style.hyperlink_id != 0 {
                        found_link = true;
                    }
                }
            }

            let tag = raw.content_tag().unwrap_or(CellContentTag::Codepoint);
            if tag == CellContentTag::Codepoint {
                let cp = raw.codepoint().unwrap_or(0);
                if cp > 0 && cp < 0x80 {
                    cells.push(Cell {
                        content: CellContent::Char(cp as u8 as char),
                        width: CellWidth::Normal,
                        style,
                    });
                    col_x = col_x.saturating_add(1);
                    continue;
                }
                let width = match raw.wide().unwrap_or(CellWide::Narrow) {
                    CellWide::Narrow => CellWidth::Normal,
                    CellWide::Wide => CellWidth::Wide,
                    CellWide::SpacerTail => CellWidth::SpacerTail,
                    CellWide::SpacerHead => CellWidth::SpacerHead,
                };
                let content = if cp == 0 {
                    CellContent::Empty
                } else {
                    char::from_u32(cp).map_or(CellContent::Empty, CellContent::Char)
                };
                cells.push(Cell {
                    content,
                    width,
                    style,
                });
                col_x = col_x.saturating_add(1);
                continue;
            }

            let width = match raw.wide().unwrap_or(CellWide::Narrow) {
                CellWide::Narrow => CellWidth::Normal,
                CellWide::Wide => CellWidth::Wide,
                CellWide::SpacerTail => CellWidth::SpacerTail,
                CellWide::SpacerHead => CellWidth::SpacerHead,
            };
            let content = match tag {
                CellContentTag::Codepoint => unreachable!(),
                CellContentTag::CodepointGrapheme => {
                    grapheme_scratch.clear();
                    if cell.graphemes_utf8(grapheme_scratch).is_ok() && !grapheme_scratch.is_empty()
                    {
                        let bounded = truncate_utf8(grapheme_scratch, MAX_GRAPHEME_BYTES);
                        let mut chars = bounded.chars();
                        match (chars.next(), chars.next()) {
                            (None, _) => CellContent::Empty,
                            (Some(only), None) => CellContent::Char(only),
                            (Some(_), Some(_)) => CellContent::Grapheme(bounded),
                        }
                    } else {
                        let cp = raw.codepoint().unwrap_or(0);
                        char::from_u32(cp)
                            .filter(|_| cp != 0)
                            .map_or(CellContent::Empty, CellContent::Char)
                    }
                }
                CellContentTag::BgColorPalette => {
                    if let Ok(PaletteIndex(idx)) = raw.bg_color_palette() {
                        style.bg = Color::Indexed(idx);
                    }
                    CellContent::Empty
                }
                CellContentTag::BgColorRgb => {
                    if let Ok(RgbColor { r, g, b }) = raw.bg_color_rgb() {
                        style.bg = Color::Rgb(r, g, b);
                    }
                    CellContent::Empty
                }
            };

            cells.push(Cell {
                content,
                width,
                style,
            });
            col_x = col_x.saturating_add(1);
        }
    }

    while cells.len() < target {
        cells.push(Cell::blank());
    }
    cells.truncate(target);
    Ok(found_link)
}

fn read_cell_hyperlink_uri(
    term: &Terminal,
    space: PointSpace,
    x: u16,
    y: u32,
    buf: &mut Vec<u8>,
) -> Option<String> {
    let coord = PointCoordinate { x, y };
    let point = match space {
        PointSpace::Active => Point::Active(coord),
        PointSpace::Viewport => Point::Viewport(coord),
        PointSpace::Screen => Point::Screen(coord),
        PointSpace::History => Point::History(coord),
    };
    let gref = term.grid_ref(point).ok()?;
    if buf.len() < 256 {
        buf.resize(256, 0);
    }
    let len = match gref.hyperlink_uri(buf) {
        Ok(0) => return None,
        Ok(n) => n,
        Err(ghostty_vt::Error::OutOfSpace { required }) => {
            if required > MAX_HYPERLINK_URI_LEN * 4 {
                return None;
            }
            buf.resize(required, 0);
            match gref.hyperlink_uri(buf) {
                Ok(n) if n > 0 => n,
                _ => return None,
            }
        }
        Err(_) => return None,
    };
    let raw = std::str::from_utf8(&buf[..len]).ok()?;
    Some(truncate_utf8(raw, MAX_HYPERLINK_URI_LEN))
}

fn map_clipboard_location(loc: ClipboardLocation) -> ClipboardTarget {
    match loc {
        ClipboardLocation::Standard => ClipboardTarget::Clipboard,
        ClipboardLocation::Primary => ClipboardTarget::Primary,
        ClipboardLocation::Selection => ClipboardTarget::Secondary,
    }
}

fn extract_clipboard_payload(contents: &[ghostty_vt::terminal::ClipboardContent]) -> Vec<u8> {
    if contents.is_empty() {
        return Vec::new();
    }
    if let Some(item) = contents
        .iter()
        .find(|c| c.mime.eq_ignore_ascii_case("text/plain;charset=utf-8"))
        .or_else(|| {
            contents
                .iter()
                .find(|c| c.mime.eq_ignore_ascii_case("text/plain"))
        })
        .or_else(|| contents.first())
    {
        return item.data.clone();
    }
    Vec::new()
}

fn map_progress_state(state: GhosttyProgressState) -> ProgressState {
    match state {
        GhosttyProgressState::Remove => ProgressState::Hidden,
        GhosttyProgressState::Set => ProgressState::Normal,
        GhosttyProgressState::Error => ProgressState::Error,
        GhosttyProgressState::Indeterminate => ProgressState::Indeterminate,
        GhosttyProgressState::Pause => ProgressState::Paused,
    }
}

fn extract_mouse_mode(term: &Terminal) -> (MouseTrackingMode, bool) {
    let m = |mode: TermMode| term.mode(mode).unwrap_or(false);
    let tracking = if m(TermMode::ANY_MOUSE) {
        MouseTrackingMode::AnyEvent
    } else if m(TermMode::BUTTON_MOUSE) {
        MouseTrackingMode::ButtonEvent
    } else if m(TermMode::X10_MOUSE) || m(TermMode::NORMAL_MOUSE) {
        MouseTrackingMode::X10
    } else {
        MouseTrackingMode::Off
    };
    let sgr = m(TermMode::SGR_MOUSE);
    (tracking, sgr)
}

fn map_mouse_button(button: MouseButton) -> Option<GhosttyMouseButton> {
    match button {
        MouseButton::None => None,
        MouseButton::Left => Some(GhosttyMouseButton::Left),
        MouseButton::Middle => Some(GhosttyMouseButton::Middle),
        MouseButton::Right => Some(GhosttyMouseButton::Right),
        MouseButton::Extra(0) => Some(GhosttyMouseButton::Four),
        MouseButton::Extra(1) => Some(GhosttyMouseButton::Five),
        MouseButton::Extra(2) => Some(GhosttyMouseButton::Six),
        MouseButton::Extra(3) => Some(GhosttyMouseButton::Seven),
        MouseButton::Extra(4) => Some(GhosttyMouseButton::Eight),
        MouseButton::Extra(5) => Some(GhosttyMouseButton::Nine),
        MouseButton::Extra(6) => Some(GhosttyMouseButton::Ten),
        MouseButton::Extra(_) => Some(GhosttyMouseButton::Eleven),
    }
}

fn map_style(st: ghostty_vt::style::Style) -> CellStyle {
    let mut attrs = 0u16;
    if st.bold {
        attrs |= CellAttrs::BOLD;
    }
    if st.faint {
        attrs |= CellAttrs::FAINT;
    }
    if st.italic {
        attrs |= CellAttrs::ITALIC;
    }
    if st.blink {
        attrs |= CellAttrs::BLINK;
    }
    if st.inverse {
        attrs |= CellAttrs::INVERSE;
    }
    if st.invisible {
        attrs |= CellAttrs::INVISIBLE;
    }
    if st.strikethrough {
        attrs |= CellAttrs::STRIKETHROUGH;
    }
    if st.overline {
        attrs |= CellAttrs::OVERLINE;
    }
    match st.underline {
        Underline::None => {}
        Underline::Single => attrs |= CellAttrs::UNDERLINE_SINGLE,
        Underline::Double => attrs |= CellAttrs::UNDERLINE_DOUBLE,
        Underline::Curly => attrs |= CellAttrs::UNDERLINE_CURLY,
        Underline::Dotted => attrs |= CellAttrs::UNDERLINE_DOTTED,
        Underline::Dashed => attrs |= CellAttrs::UNDERLINE_DASHED,
        _ => attrs |= CellAttrs::UNDERLINE_SINGLE,
    }

    CellStyle {
        fg: map_style_color(st.fg_color),
        bg: map_style_color(st.bg_color),
        underline_color: map_style_color(st.underline_color),
        attrs: CellAttrs(attrs),
        hyperlink_id: 0,
    }
}

fn map_style_color(color: StyleColor) -> Color {
    match color {
        StyleColor::None => Color::Default,
        StyleColor::Palette(PaletteIndex(idx)) => Color::Indexed(idx),
        StyleColor::Rgb(RgbColor { r, g, b }) => Color::Rgb(r, g, b),
    }
}

fn extract_cursor(snap: &ghostty_vt::render::Snapshot<'_>) -> Result<CursorState, String> {
    let c = snap
        .cursor()
        .map_err(|e| format!("ghostty snapshot.cursor failed: {e}"))?;
    let (col, row, in_viewport) = match c.viewport {
        Some(vp) => (vp.x, vp.y, true),
        None => (0, 0, false),
    };
    let shape = match c.visual_style {
        CursorVisualStyle::Block => CursorShape::Block,
        CursorVisualStyle::Underline => CursorShape::Underline,
        CursorVisualStyle::Bar => CursorShape::Bar,
        CursorVisualStyle::BlockHollow => CursorShape::HollowBlock,
        _ => CursorShape::Block,
    };
    Ok(CursorState {
        col,
        row,
        visible: c.visible && in_viewport,
        shape,
        blinking: c.blinking,
    })
}

fn extract_modes(term: &Terminal, screen: ScreenKind) -> TerminalModes {
    let mut bits = 0u32;
    let m = |mode: TermMode| term.mode(mode).unwrap_or(false);
    if m(TermMode::WRAPAROUND) {
        bits |= TerminalModes::AUTO_WRAP;
    }
    if m(TermMode::ORIGIN) {
        bits |= TerminalModes::ORIGIN_MODE;
    }
    if m(TermMode::DECCKM) {
        bits |= TerminalModes::APPLICATION_CURSOR_KEYS;
    }
    if m(TermMode::KEYPAD_KEYS) {
        bits |= TerminalModes::APPLICATION_KEYPAD;
    }
    if m(TermMode::BRACKETED_PASTE) {
        bits |= TerminalModes::BRACKETED_PASTE;
    }
    if m(TermMode::FOCUS_EVENT) {
        bits |= TerminalModes::FOCUS_REPORTING;
    }
    if m(TermMode::X10_MOUSE) || m(TermMode::NORMAL_MOUSE) {
        bits |= TerminalModes::MOUSE_X10;
    }
    if m(TermMode::BUTTON_MOUSE) {
        bits |= TerminalModes::MOUSE_BUTTON_EVENT;
    }
    if m(TermMode::ANY_MOUSE) {
        bits |= TerminalModes::MOUSE_ANY_EVENT;
    }
    if m(TermMode::SGR_MOUSE) {
        bits |= TerminalModes::MOUSE_SGR_EXT;
    }
    if screen == ScreenKind::Alternate {
        bits |= TerminalModes::ALT_SCREEN;
    }
    if m(TermMode::SYNC_OUTPUT) {
        bits |= TerminalModes::SYNCHRONIZED_OUTPUT;
    }
    if m(TermMode::REVERSE_COLORS) {
        bits |= TerminalModes::REVERSE_VIDEO;
    }
    if m(TermMode::INSERT) {
        bits |= TerminalModes::INSERT_MODE;
    }
    if m(TermMode::LINEFEED) {
        bits |= TerminalModes::LINEFEED_NEWLINE;
    }
    if term.kitty_keyboard_flags().is_ok_and(|f| !f.is_empty()) {
        bits |= TerminalModes::KITTY_KEYBOARD_ACTIVE;
    }
    TerminalModes(bits)
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

fn map_modifiers(m: Modifiers) -> Mods {
    let mut out = Mods::empty();
    if (m.0 & Modifiers::SHIFT) != 0 {
        out |= Mods::SHIFT;
    }
    if (m.0 & Modifiers::CTRL) != 0 {
        out |= Mods::CTRL;
    }
    if (m.0 & (Modifiers::ALT | Modifiers::META)) != 0 {
        out |= Mods::ALT;
    }
    if (m.0 & Modifiers::SUPER) != 0 {
        out |= Mods::SUPER;
    }
    if (m.0 & Modifiers::CAPS_LOCK) != 0 {
        out |= Mods::CAPS_LOCK;
    }
    if (m.0 & Modifiers::NUM_LOCK) != 0 {
        out |= Mods::NUM_LOCK;
    }
    out
}

fn map_special_key(key: KeyCode) -> Option<Key> {
    match key {
        KeyCode::Enter => Some(Key::Enter),
        KeyCode::Tab => Some(Key::Tab),
        KeyCode::Backspace => Some(Key::Backspace),
        KeyCode::Escape => Some(Key::Escape),
        KeyCode::Up => Some(Key::ArrowUp),
        KeyCode::Down => Some(Key::ArrowDown),
        KeyCode::Left => Some(Key::ArrowLeft),
        KeyCode::Right => Some(Key::ArrowRight),
        KeyCode::Home => Some(Key::Home),
        KeyCode::End => Some(Key::End),
        KeyCode::PageUp => Some(Key::PageUp),
        KeyCode::PageDown => Some(Key::PageDown),
        KeyCode::Insert => Some(Key::Insert),
        KeyCode::Delete => Some(Key::Delete),
        KeyCode::F(1) => Some(Key::F1),
        KeyCode::F(2) => Some(Key::F2),
        KeyCode::F(3) => Some(Key::F3),
        KeyCode::F(4) => Some(Key::F4),
        KeyCode::F(5) => Some(Key::F5),
        KeyCode::F(6) => Some(Key::F6),
        KeyCode::F(7) => Some(Key::F7),
        KeyCode::F(8) => Some(Key::F8),
        KeyCode::F(9) => Some(Key::F9),
        KeyCode::F(10) => Some(Key::F10),
        KeyCode::F(11) => Some(Key::F11),
        KeyCode::F(12) => Some(Key::F12),
        KeyCode::F(13) => Some(Key::F13),
        KeyCode::F(14) => Some(Key::F14),
        KeyCode::F(15) => Some(Key::F15),
        KeyCode::F(16) => Some(Key::F16),
        KeyCode::F(17) => Some(Key::F17),
        KeyCode::F(18) => Some(Key::F18),
        KeyCode::F(19) => Some(Key::F19),
        KeyCode::F(20) => Some(Key::F20),
        KeyCode::F(21) => Some(Key::F21),
        KeyCode::F(22) => Some(Key::F22),
        KeyCode::F(23) => Some(Key::F23),
        KeyCode::F(24) => Some(Key::F24),
        KeyCode::F(25) => Some(Key::F25),
        KeyCode::Char(_) | KeyCode::Null | KeyCode::F(_) => None,
    }
}

fn char_to_ghostty_key(ch: char) -> Option<(Key, char, bool)> {
    let (key, unshifted, shifted) = match ch {
        'a' => (Key::A, 'a', false),
        'A' => (Key::A, 'a', true),
        'b' => (Key::B, 'b', false),
        'B' => (Key::B, 'b', true),
        'c' => (Key::C, 'c', false),
        'C' => (Key::C, 'c', true),
        'd' => (Key::D, 'd', false),
        'D' => (Key::D, 'd', true),
        'e' => (Key::E, 'e', false),
        'E' => (Key::E, 'e', true),
        'f' => (Key::F, 'f', false),
        'F' => (Key::F, 'f', true),
        'g' => (Key::G, 'g', false),
        'G' => (Key::G, 'g', true),
        'h' => (Key::H, 'h', false),
        'H' => (Key::H, 'h', true),
        'i' => (Key::I, 'i', false),
        'I' => (Key::I, 'i', true),
        'j' => (Key::J, 'j', false),
        'J' => (Key::J, 'j', true),
        'k' => (Key::K, 'k', false),
        'K' => (Key::K, 'k', true),
        'l' => (Key::L, 'l', false),
        'L' => (Key::L, 'l', true),
        'm' => (Key::M, 'm', false),
        'M' => (Key::M, 'm', true),
        'n' => (Key::N, 'n', false),
        'N' => (Key::N, 'n', true),
        'o' => (Key::O, 'o', false),
        'O' => (Key::O, 'o', true),
        'p' => (Key::P, 'p', false),
        'P' => (Key::P, 'p', true),
        'q' => (Key::Q, 'q', false),
        'Q' => (Key::Q, 'q', true),
        'r' => (Key::R, 'r', false),
        'R' => (Key::R, 'r', true),
        's' => (Key::S, 's', false),
        'S' => (Key::S, 's', true),
        't' => (Key::T, 't', false),
        'T' => (Key::T, 't', true),
        'u' => (Key::U, 'u', false),
        'U' => (Key::U, 'u', true),
        'v' => (Key::V, 'v', false),
        'V' => (Key::V, 'v', true),
        'w' => (Key::W, 'w', false),
        'W' => (Key::W, 'w', true),
        'x' => (Key::X, 'x', false),
        'X' => (Key::X, 'x', true),
        'y' => (Key::Y, 'y', false),
        'Y' => (Key::Y, 'y', true),
        'z' => (Key::Z, 'z', false),
        'Z' => (Key::Z, 'z', true),
        '0' => (Key::Digit0, '0', false),
        ')' => (Key::Digit0, '0', true),
        '1' => (Key::Digit1, '1', false),
        '!' => (Key::Digit1, '1', true),
        '2' => (Key::Digit2, '2', false),
        '@' => (Key::Digit2, '2', true),
        '3' => (Key::Digit3, '3', false),
        '#' => (Key::Digit3, '3', true),
        '4' => (Key::Digit4, '4', false),
        '$' => (Key::Digit4, '4', true),
        '5' => (Key::Digit5, '5', false),
        '%' => (Key::Digit5, '5', true),
        '6' => (Key::Digit6, '6', false),
        '^' => (Key::Digit6, '6', true),
        '7' => (Key::Digit7, '7', false),
        '&' => (Key::Digit7, '7', true),
        '8' => (Key::Digit8, '8', false),
        '*' => (Key::Digit8, '8', true),
        '9' => (Key::Digit9, '9', false),
        '(' => (Key::Digit9, '9', true),
        ' ' => (Key::Space, ' ', false),
        '-' => (Key::Minus, '-', false),
        '_' => (Key::Minus, '-', true),
        '=' => (Key::Equal, '=', false),
        '+' => (Key::Equal, '=', true),
        '[' => (Key::BracketLeft, '[', false),
        '{' => (Key::BracketLeft, '[', true),
        ']' => (Key::BracketRight, ']', false),
        '}' => (Key::BracketRight, ']', true),
        '\\' => (Key::Backslash, '\\', false),
        '|' => (Key::Backslash, '\\', true),
        ';' => (Key::Semicolon, ';', false),
        ':' => (Key::Semicolon, ';', true),
        '\'' => (Key::Quote, '\'', false),
        '"' => (Key::Quote, '\'', true),
        '`' => (Key::Backquote, '`', false),
        '~' => (Key::Backquote, '`', true),
        ',' => (Key::Comma, ',', false),
        '<' => (Key::Comma, ',', true),
        '.' => (Key::Period, '.', false),
        '>' => (Key::Period, '.', true),
        '/' => (Key::Slash, '/', false),
        '?' => (Key::Slash, '/', true),
        _ => return None,
    };
    Some((key, unshifted, shifted))
}
