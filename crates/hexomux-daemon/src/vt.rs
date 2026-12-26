use std::sync::Arc;

use ghostty_vt::key::{Action, Encoder as KeyEncoder, Event as KeyEvent, Key, Mods, OptionAsAlt};
use ghostty_vt::render::{CellIterator, CursorVisualStyle, Dirty, RowIterator};
use ghostty_vt::screen::{CellContentTag, CellWide, Screen};
use ghostty_vt::style::{PaletteIndex, RgbColor, StyleColor, Underline};
use ghostty_vt::terminal::Mode as TermMode;
use ghostty_vt::{Event as VtEvent, RenderState, Terminal, TerminalOptions};

use hexomux_proto::{
    Cell, CellAttrs, CellContent, CellStyle, CellWidth, Color, CursorShape, CursorState, DirtyRow,
    GridRow, KeyCode, KeyEventKind, Message, Modifiers, RowFlags, ScreenKind, TerminalModes,
    TerminalRef, MAX_GRAPHEME_BYTES, MAX_TITLE_LEN,
};

/// Default per-terminal scrollback memory cap (16 MiB) paired with a 10,000-line cap.
const DEFAULT_MAX_SCROLLBACK_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_MAX_SCROLLBACK_LINES: usize = 10_000;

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
    pub rows_data: Vec<Arc<GridRow>>,
    pub row_seq: Vec<u64>,
    pub frame_seq: u64,
    /// Minimum `frame_seq` at which a full `GRID_SNAPSHOT` became mandatory (resize, screen switch,
    /// initial frame, or respawn). Any subscriber with `last_sent_seq < snapshot_seq` receives a
    /// full atomic `GRID_SNAPSHOT`.
    pub snapshot_seq: u64,
    pub title_seq: u64,
}

impl CanonicalGrid {
    pub fn blank(cols: u16, rows: u16) -> Self {
        let count = usize::from(rows);
        let blank_row = Arc::new(GridRow::blank(cols));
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
            rows_data: vec![blank_row; count],
            row_seq: vec![1; count],
            frame_seq: 1,
            snapshot_seq: 1,
            title_seq: 1,
        }
    }

    /// Build a full atomic `GRID_SNAPSHOT` message for this canonical state.
    pub fn snapshot_message(&self, terminal_ref: TerminalRef) -> Message {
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
            rows_data: self.rows_data.iter().map(|r| (**r).clone()).collect(),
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
        for (idx, row) in self.rows_data.iter().enumerate() {
            if self.row_seq.get(idx).copied().unwrap_or(0) > base_seq {
                dirty_rows.push(DirtyRow {
                    row_index: idx as u16,
                    row: (**row).clone(),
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

/// `!Send` per-terminal VT engine backed by `libghostty-vt`.
///
/// Lives exclusively on its assigned Tokio `LocalSet` shard thread.
pub struct VtEngine {
    term: Terminal,
    render_state: RenderState,
    row_iter: RowIterator,
    cell_iter: CellIterator,
    key_encoder: KeyEncoder,
    grid: CanonicalGrid,
    render_held: bool,
    grapheme_scratch: String,
}

/// Side effects produced by feeding a chunk of PTY bytes into [`VtEngine`].
#[derive(Debug, Default)]
pub struct VtStepOutput {
    /// Query replies (DSR, DA, DECRQM, etc.) that must be written back to the PTY master.
    pub pty_replies: Vec<Vec<u8>>,
    /// Whether the visible grid, cursor, modes, title, or scrollback count changed.
    pub grid_changed: bool,
    /// Whether DEC mode 2026 synchronized output is currently holding publication.
    pub sync_held: bool,
}

impl VtEngine {
    pub fn new(cols: u16, rows: u16) -> Result<Self, String> {
        let mut term = Terminal::new(TerminalOptions {
            cols,
            rows,
            max_scrollback: DEFAULT_MAX_SCROLLBACK_BYTES,
        })
        .map_err(|e| format!("ghostty Terminal::new failed: {e}"))?;

        let _ = term.set_scrollback_max_lines(Some(DEFAULT_MAX_SCROLLBACK_LINES));
        // Enable mode 2027 (Unicode grapheme clustering) by default so ZWJ emoji and combining
        // sequences cluster natively out of the box (apps can still toggle via CSI ? 2027 l/h).
        let _ = term.set_mode(TermMode::GRAPHEME_CLUSTER, true);

        let render_state =
            RenderState::new().map_err(|e| format!("ghostty RenderState::new failed: {e}"))?;
        let row_iter =
            RowIterator::new().map_err(|e| format!("ghostty RowIterator::new failed: {e}"))?;
        let cell_iter =
            CellIterator::new().map_err(|e| format!("ghostty CellIterator::new failed: {e}"))?;
        let key_encoder =
            KeyEncoder::new().map_err(|e| format!("ghostty KeyEncoder::new failed: {e}"))?;

        let mut engine = Self {
            term,
            render_state,
            row_iter,
            cell_iter,
            key_encoder,
            grid: CanonicalGrid::blank(cols, rows),
            render_held: false,
            grapheme_scratch: String::with_capacity(64),
        };
        engine.sync_grid(true)?;
        Ok(engine)
    }

    pub fn grid(&self) -> &CanonicalGrid {
        &self.grid
    }

    pub fn is_sync_held(&self) -> bool {
        self.render_held
    }

    /// Feed raw PTY output bytes into `libghostty-vt` and update the canonical grid.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<VtStepOutput, String> {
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
                VtEvent::TitleChanged(_)
                | VtEvent::Bell
                | VtEvent::PwdChanged(_)
                | VtEvent::ClipboardWrite(_)
                | VtEvent::DesktopNotification { .. }
                | VtEvent::ProgressReport { .. } => {}
            }
        }

        // Also check the mode flag directly in case 2026 was toggled in the same chunk.
        self.render_held = self.term.mode(TermMode::SYNC_OUTPUT).unwrap_or(false);
        out.sync_held = self.render_held;

        if !self.render_held {
            out.grid_changed = self.sync_grid(false)?;
        }
        Ok(out)
    }

    /// Force-flush the canonical grid even if synchronized output was held (safety timeout).
    pub fn force_flush(&mut self) -> Result<bool, String> {
        self.render_held = false;
        self.sync_grid(false)
    }

    /// Resize the VT terminal grid and immediately produce a full atomic snapshot frame.
    pub fn resize(
        &mut self,
        cols: u16,
        rows: u16,
        cell_width_px: u16,
        cell_height_px: u16,
    ) -> Result<bool, String> {
        self.term
            .resize(
                cols,
                rows,
                u32::from(cell_width_px),
                u32::from(cell_height_px),
            )
            .map_err(|e| format!("ghostty resize failed: {e}"))?;
        self.sync_grid(true)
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

    /// Encode a protocol `INPUT_KEY` event according to the terminal's active keyboard modes.
    pub fn encode_key(
        &mut self,
        key: KeyCode,
        modifiers: Modifiers,
        event_kind: KeyEventKind,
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
                        // Let ghostty derive Ctrl/Alt control sequences from key + mods + unshifted_codepoint.
                        ev.set_utf8::<&str>(None);
                    } else {
                        if mods.contains(Mods::SHIFT) {
                            ev.set_consumed_mods(Mods::SHIFT);
                        }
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

    /// Synchronize `self.grid` from `self.term` via `self.render_state`.
    fn sync_grid(&mut self, force_snapshot: bool) -> Result<bool, String> {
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
            let mut new_rows = Vec::with_capacity(row_count);
            {
                let mut ri = self
                    .row_iter
                    .update(&snap)
                    .map_err(|e| format!("ghostty rows.update failed: {e}"))?;
                while let Some(row) = ri.next() {
                    new_rows.push(Arc::new(extract_row(
                        row,
                        &mut self.cell_iter,
                        cols,
                        &mut self.grapheme_scratch,
                    )?));
                }
            }
            while new_rows.len() < row_count {
                new_rows.push(Arc::new(GridRow::blank(cols)));
            }
            new_rows.truncate(row_count);

            self.grid.cols = cols;
            self.grid.rows = rows;
            self.grid.rows_data = new_rows;
            self.grid.row_seq = vec![next_seq; row_count];
            self.grid.snapshot_seq = next_seq;
        } else if dirty == Dirty::Full {
            let mut ri = self
                .row_iter
                .update(&snap)
                .map_err(|e| format!("ghostty rows.update failed: {e}"))?;
            let mut y = 0usize;
            while let Some(row) = ri.next() {
                if y < self.grid.rows_data.len() {
                    let extracted =
                        extract_row(row, &mut self.cell_iter, cols, &mut self.grapheme_scratch)?;
                    if *self.grid.rows_data[y] != extracted {
                        self.grid.rows_data[y] = Arc::new(extracted);
                        self.grid.row_seq[y] = next_seq;
                    }
                }
                y += 1;
            }
        } else if dirty == Dirty::Partial {
            let mut ri = self
                .row_iter
                .update(&snap)
                .map_err(|e| format!("ghostty rows.update failed: {e}"))?;
            while let Some((y, row)) = ri.next_dirty() {
                let idx = usize::from(y);
                if idx < self.grid.rows_data.len() {
                    let extracted =
                        extract_row(row, &mut self.cell_iter, cols, &mut self.grapheme_scratch)?;
                    self.grid.rows_data[idx] = Arc::new(extracted);
                    self.grid.row_seq[idx] = next_seq;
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

fn extract_row(
    row: &ghostty_vt::render::RowIteration<'_>,
    cell_iter: &mut CellIterator,
    cols: u16,
    grapheme_scratch: &mut String,
) -> Result<GridRow, String> {
    let raw_row = row
        .raw_row()
        .map_err(|e| format!("ghostty raw_row failed: {e}"))?;
    let mut flags_bits = 0u8;
    if raw_row.is_wrapped().unwrap_or(false) {
        flags_bits |= RowFlags::WRAPPED;
    }

    let target = usize::from(cols);
    let mut cells = Vec::with_capacity(target);
    let mut ci = cell_iter
        .update(row)
        .map_err(|e| format!("ghostty cells.update failed: {e}"))?;

    while let Some(cell) = ci.next() {
        let raw = cell
            .raw_cell()
            .map_err(|e| format!("ghostty raw_cell failed: {e}"))?;

        let width = match raw.wide().unwrap_or(CellWide::Narrow) {
            CellWide::Narrow => CellWidth::Normal,
            CellWide::Wide => CellWidth::Wide,
            CellWide::SpacerTail => CellWidth::SpacerTail,
            CellWide::SpacerHead => CellWidth::SpacerHead,
        };

        let mut style = if cell.has_styling().unwrap_or(false) {
            match cell.style() {
                Ok(st) => map_style(st),
                Err(_) => CellStyle::default(),
            }
        } else {
            CellStyle::default()
        };

        let tag = raw.content_tag().unwrap_or(CellContentTag::Codepoint);
        let content = match tag {
            CellContentTag::Codepoint => {
                let cp = raw.codepoint().unwrap_or(0);
                if cp == 0 {
                    CellContent::Empty
                } else {
                    match char::from_u32(cp) {
                        Some(ch) => CellContent::Char(ch),
                        None => CellContent::Empty,
                    }
                }
            }
            CellContentTag::CodepointGrapheme => {
                grapheme_scratch.clear();
                if cell.graphemes_utf8(grapheme_scratch).is_ok() && !grapheme_scratch.is_empty() {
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
    }

    while cells.len() < target {
        cells.push(Cell::blank());
    }
    cells.truncate(target);

    Ok(GridRow {
        flags: RowFlags(flags_bits),
        cells,
    })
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
