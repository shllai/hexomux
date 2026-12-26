use hexomux_proto::{
    Cell, CellAttrs, CellStyle, CellWidth, Color, CursorShape, CursorState, DirtyRow, GridRow,
    Incarnation, KeyCode, Message, Modifiers, RowFlags, ScreenKind, ScrollbackAnchor,
    ScrollbackPageFlags, SignalKind, TerminalId, TerminalInfo, TerminalModes, TerminalRef,
    TerminalState,
};

/// Helper for placing ASCII/Unicode/wide/grapheme content into a `GridRow`
/// while preserving `Wide` + `SpacerTail` and `SpacerHead` wrap invariants.
pub fn write_text_to_row(
    row: &mut GridRow,
    start_col: usize,
    text: &str,
    style: CellStyle,
) -> usize {
    let cols = row.cells.len();
    let mut col = start_col;
    for ch in text.chars() {
        let w = char_display_width(ch);
        if w == 2 {
            if col + 1 >= cols {
                if col < cols {
                    row.cells[col] = Cell::spacer_head(style);
                    row.flags.0 |= RowFlags::WRAPPED;
                }
                return cols;
            }
            row.cells[col] = Cell::wide(ch, style);
            row.cells[col + 1] = Cell::spacer_tail(style);
            col += 2;
        } else {
            if col >= cols {
                return cols;
            }
            row.cells[col] = Cell::ascii(ch, style);
            col += 1;
        }
    }
    col
}

/// Write a multi-codepoint grapheme cluster at `col` with explicit display width (1 or 2).
pub fn write_grapheme_to_row(
    row: &mut GridRow,
    col: usize,
    grapheme: &str,
    wide: bool,
    style: CellStyle,
) -> usize {
    let cols = row.cells.len();
    if wide {
        if col + 1 >= cols {
            if col < cols {
                row.cells[col] = Cell::spacer_head(style);
                row.flags.0 |= RowFlags::WRAPPED;
            }
            return cols;
        }
        row.cells[col] = Cell::grapheme(grapheme, CellWidth::Wide, style);
        row.cells[col + 1] = Cell::spacer_tail(style);
        col + 2
    } else if col < cols {
        row.cells[col] = Cell::grapheme(grapheme, CellWidth::Normal, style);
        col + 1
    } else {
        cols
    }
}

/// Minimal deterministic East-Asian wide character classifier for synthetic grids.
fn char_display_width(ch: char) -> usize {
    let cp = ch as u32;
    if matches!(
        cp,
        0x1100..=0x115F
            | 0x2E80..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x2FFFD
    ) {
        2
    } else {
        1
    }
}

/// A deterministic synthetic live terminal used by the mock server.
#[derive(Debug, Clone)]
pub struct SyntheticTerminal {
    pub terminal_ref: TerminalRef,
    pub cols: u16,
    pub rows: u16,
    pub state: TerminalState,
    pub title: String,
    pub screen: ScreenKind,
    pub cursor: CursorState,
    pub modes: TerminalModes,
    pub frame_seq: u64,
    pub event_seq: u64,
    pub created_at_ms: u64,
    pub tick: u64,
    pub seed: u64,
    pub last_input: String,
    pub grid: Vec<GridRow>,
    pub scrollback: Vec<GridRow>,
    /// Per-row `frame_seq` of the most recent modification to each row (for exact coalesced updates).
    pub row_modified_seq: Vec<u64>,
    /// Minimum `frame_seq` that requires a full `GridSnapshot` (resized, respawned, or screen switched).
    pub last_snapshot_seq: u64,
}

impl SyntheticTerminal {
    pub fn new(
        terminal_id: u64,
        incarnation: u64,
        cols: u16,
        rows: u16,
        seed: u64,
        created_at_ms: u64,
    ) -> Self {
        let terminal_ref = TerminalRef::new(terminal_id, incarnation);
        let title = format!("mock-term-{terminal_id:04}");
        let mut term = Self {
            terminal_ref,
            cols,
            rows,
            state: TerminalState::Running,
            title,
            screen: ScreenKind::Normal,
            cursor: CursorState {
                col: 0,
                row: 0,
                visible: true,
                shape: CursorShape::Block,
                blinking: true,
            },
            modes: TerminalModes(
                TerminalModes::AUTO_WRAP
                    | TerminalModes::BRACKETED_PASTE
                    | TerminalModes::MOUSE_SGR_EXT,
            ),
            frame_seq: 1,
            event_seq: 0,
            created_at_ms,
            tick: 0,
            seed,
            last_input: String::new(),
            grid: vec![GridRow::blank(cols); usize::from(rows)],
            scrollback: Vec::new(),
            row_modified_seq: vec![1; usize::from(rows)],
            last_snapshot_seq: 1,
        };
        term.populate_scrollback();
        term.render_full_grid();
        term
    }

    pub fn info(&self) -> TerminalInfo {
        TerminalInfo {
            terminal_ref: self.terminal_ref,
            cols: self.cols,
            rows: self.rows,
            state: self.state,
            title: self.title.clone(),
            created_at_ms: self.created_at_ms,
        }
    }

    fn populate_scrollback(&mut self) {
        self.scrollback.clear();
        let count = 32usize;
        let style = CellStyle {
            fg: Color::Indexed(246),
            ..CellStyle::default()
        };
        for i in 0..count {
            let mut row = GridRow::blank(self.cols);
            let line = format!(
                "[hist {:03}] term={:#x} inc={} seed={}",
                i, self.terminal_ref.terminal_id.0, self.terminal_ref.incarnation.0, self.seed
            );
            write_text_to_row(&mut row, 0, &line, style);
            self.scrollback.push(row);
        }
    }

    pub fn render_full_grid(&mut self) {
        self.grid = vec![GridRow::blank(self.cols); usize::from(self.rows)];
        let rows = usize::from(self.rows);
        let cols = usize::from(self.cols);
        let id = self.terminal_ref.terminal_id.0;
        let inc = self.terminal_ref.incarnation.0;

        // Row 0: Header banner with truecolor background
        if rows > 0 {
            let hue = ((id.wrapping_mul(37).wrapping_add(self.seed)) % 200) as u8;
            let header_style = CellStyle {
                fg: Color::Rgb(255, 255, 255),
                bg: Color::Rgb(30 + (hue / 3), 50 + (hue / 2), 110 + (hue / 2)),
                attrs: CellAttrs(CellAttrs::BOLD),
                ..CellStyle::default()
            };
            for c in &mut self.grid[0].cells {
                c.style = header_style;
            }
            let banner = format!(
                " HEXOMUX MOCK | id={id} inc={inc} | {}x{} | tick={}",
                self.cols, self.rows, self.tick
            );
            write_text_to_row(&mut self.grid[0], 0, &banner, header_style);
        }

        // Row 1: Truecolor animated gradient bar
        if rows > 1 {
            self.render_gradient_row(1);
        }

        // Row 2: Interactive input echo line
        if rows > 2 {
            self.render_input_row(2);
        }

        // Row 3: Wide CJK + Emoji grapheme showcase
        if rows > 3 {
            let cjk_style = CellStyle {
                fg: Color::Indexed(222),
                ..CellStyle::default()
            };
            let mut col = write_text_to_row(
                &mut self.grid[3],
                0,
                "CJK: 日本語 漢字 한글  Emoji: ",
                cjk_style,
            );
            col = write_grapheme_to_row(&mut self.grid[3], col, "👨‍👩‍👧‍👦", true, cjk_style);
            col = write_text_to_row(&mut self.grid[3], col, " ", cjk_style);
            col = write_grapheme_to_row(&mut self.grid[3], col, "🚀", true, cjk_style);
            col = write_text_to_row(&mut self.grid[3], col, " ", cjk_style);
            let _ = write_grapheme_to_row(&mut self.grid[3], col, "e\u{0301}", false, cjk_style);
        }

        // Rows 4..rows: Deterministic scrolling log lines
        for r in 4..rows {
            self.render_log_row(r);
        }

        self.cursor.col = ((self.tick as usize) % cols.max(1)) as u16;
        self.cursor.row = (rows.saturating_sub(1).min(2)) as u16;
    }

    fn render_gradient_row(&mut self, row_idx: usize) {
        let phase = (self
            .tick
            .wrapping_mul(5)
            .wrapping_add(self.terminal_ref.terminal_id.0 * 11)) as usize;
        let row = &mut self.grid[row_idx];
        row.flags = RowFlags::NONE;
        for (c, cell) in row.cells.iter_mut().enumerate() {
            let r_val = (((c * 4 + phase) % 256) as u8).max(20);
            let g_val = (((c * 2 + phase * 2) % 256) as u8).max(20);
            let b_val = (255u8).saturating_sub(((c * 3 + phase) % 256) as u8);
            *cell = Cell::ascii(
                '▀',
                CellStyle {
                    fg: Color::Rgb(r_val, g_val, b_val),
                    bg: Color::Rgb(r_val / 2, g_val / 2, b_val / 2),
                    ..CellStyle::default()
                },
            );
        }
    }

    fn render_input_row(&mut self, row_idx: usize) {
        let mut row = GridRow::blank(self.cols);
        let prompt_style = CellStyle {
            fg: Color::Rgb(120, 230, 160),
            attrs: CellAttrs(CellAttrs::BOLD),
            ..CellStyle::default()
        };
        let col = write_text_to_row(&mut row, 0, "input> ", prompt_style);
        let text_style = CellStyle {
            fg: Color::Indexed(255),
            ..CellStyle::default()
        };
        write_text_to_row(&mut row, col, &self.last_input, text_style);
        self.grid[row_idx] = row;
    }

    fn render_log_row(&mut self, row_idx: usize) {
        let mut row = GridRow::blank(self.cols);
        let line_no = self.tick.wrapping_add(row_idx as u64);
        let style = CellStyle {
            fg: Color::Indexed(((line_no + self.terminal_ref.terminal_id.0) % 6 + 32) as u8),
            ..CellStyle::default()
        };
        let msg = format!(
            "[{:06}] term={} inc={} stream_ok delta_row={row_idx}",
            line_no, self.terminal_ref.terminal_id.0, self.terminal_ref.incarnation.0
        );
        write_text_to_row(&mut row, 0, &msg, style);
        self.grid[row_idx] = row;
    }

    /// Build a full atomic `GRID_SNAPSHOT` for the current state.
    pub fn snapshot_message(&self) -> Message {
        Message::GridSnapshot {
            terminal_ref: self.terminal_ref,
            frame_seq: self.frame_seq,
            cols: self.cols,
            rows: self.rows,
            screen: self.screen,
            cursor: self.cursor,
            modes: self.modes,
            title: self.title.clone(),
            scrollback_lines: self.scrollback.len() as u32,
            rows_data: self.grid.clone(),
        }
    }

    /// Advance the terminal by one synthetic tick, updating a small set of dirty rows.
    /// Returns the indices of rows dirtied during this tick.
    pub fn advance_tick(&mut self) -> Vec<u16> {
        if !matches!(self.state, TerminalState::Running) {
            return Vec::new();
        }
        self.tick = self.tick.wrapping_add(1);
        self.frame_seq = self.frame_seq.wrapping_add(1);

        let rows = usize::from(self.rows);
        let cols = usize::from(self.cols);
        let mut dirty = Vec::new();

        // Update header tick counter (row 0)
        if rows > 0 {
            let id = self.terminal_ref.terminal_id.0;
            let inc = self.terminal_ref.incarnation.0;
            let hue = ((id.wrapping_mul(37).wrapping_add(self.seed)) % 200) as u8;
            let header_style = CellStyle {
                fg: Color::Rgb(255, 255, 255),
                bg: Color::Rgb(30 + (hue / 3), 50 + (hue / 2), 110 + (hue / 2)),
                attrs: CellAttrs(CellAttrs::BOLD),
                ..CellStyle::default()
            };
            let mut row = GridRow::blank(self.cols);
            for c in &mut row.cells {
                c.style = header_style;
            }
            let banner = format!(
                " HEXOMUX MOCK | id={id} inc={inc} | {}x{} | tick={}",
                self.cols, self.rows, self.tick
            );
            write_text_to_row(&mut row, 0, &banner, header_style);
            self.grid[0] = row;
            dirty.push(0);
        }

        // Animate gradient row (row 1)
        if rows > 1 {
            self.render_gradient_row(1);
            dirty.push(1);
        }

        // Rotate one log row per tick to keep updates compact and realistic
        if rows > 4 {
            let log_row = 4 + ((self.tick as usize) % (rows - 4));
            self.render_log_row(log_row);
            dirty.push(log_row as u16);
        }

        // Cycle cursor shape subtly every 30 ticks
        self.cursor.shape = match (self.tick / 30) % 4 {
            0 => CursorShape::Block,
            1 => CursorShape::Underline,
            2 => CursorShape::Bar,
            _ => CursorShape::HollowBlock,
        };
        self.cursor.col = ((self.tick as usize) % cols.max(1)) as u16;
        for &row_idx in &dirty {
            if let Some(slot) = self.row_modified_seq.get_mut(usize::from(row_idx)) {
                *slot = self.frame_seq;
            }
        }
        dirty
    }

    /// Build either a full `GridSnapshot` or a coalesced `GridUpdate` for a subscriber
    /// whose last received sequence number was `last_sent_seq`.
    /// Returns `None` if the subscriber is already up to date.
    pub fn frame_for_subscriber(&self, last_sent_seq: u64) -> Option<Message> {
        if last_sent_seq >= self.frame_seq {
            return None;
        }
        if last_sent_seq == 0 || last_sent_seq < self.last_snapshot_seq {
            return Some(self.snapshot_message());
        }
        let dirty_indices: Vec<u16> = self
            .row_modified_seq
            .iter()
            .enumerate()
            .filter_map(|(idx, &mod_seq)| {
                if mod_seq > last_sent_seq {
                    Some(idx as u16)
                } else {
                    None
                }
            })
            .collect();
        Some(self.build_update_message(last_sent_seq, &dirty_indices))
    }

    /// Build a `GRID_UPDATE` carrying the specified dirty rows relative to `base_seq`.
    pub fn build_update_message(&self, base_seq: u64, dirty_indices: &[u16]) -> Message {
        let mut dirty_rows = Vec::with_capacity(dirty_indices.len());
        for &idx in dirty_indices {
            if let Some(row) = self.grid.get(usize::from(idx)) {
                dirty_rows.push(DirtyRow {
                    row_index: idx,
                    row: row.clone(),
                });
            }
        }
        Message::GridUpdate {
            terminal_ref: self.terminal_ref,
            base_seq,
            frame_seq: self.frame_seq,
            cols: self.cols,
            rows: self.rows,
            screen: self.screen,
            cursor: self.cursor,
            modes: self.modes,
            title: None,
            scrollback_lines: self.scrollback.len() as u32,
            dirty_rows,
        }
    }

    pub fn apply_input_text(&mut self, text: &str) {
        self.last_input.push_str(text);
        if self.last_input.len() > 256 {
            let mut split = self.last_input.len() - 128;
            while split < self.last_input.len() && !self.last_input.is_char_boundary(split) {
                split += 1;
            }
            self.last_input.drain(..split);
        }
        self.frame_seq = self.frame_seq.wrapping_add(1);
        if self.rows > 2 {
            self.render_input_row(2);
            self.row_modified_seq[2] = self.frame_seq;
        }
    }

    pub fn apply_input_key(&mut self, key: KeyCode, modifiers: Modifiers) {
        let repr = match key {
            KeyCode::Char(c) => {
                if (modifiers.0 & Modifiers::CTRL) != 0 {
                    format!("^({})", c.to_ascii_uppercase())
                } else {
                    c.to_string()
                }
            }
            KeyCode::Enter => "<CR>".into(),
            KeyCode::Backspace => {
                self.last_input.pop();
                String::new()
            }
            KeyCode::Tab => "<TAB>".into(),
            KeyCode::Escape => "<ESC>".into(),
            KeyCode::F(n) => format!("<F{n}>"),
            other => format!("<{other:?}>"),
        };
        if !repr.is_empty() {
            self.apply_input_text(&repr);
        } else {
            self.frame_seq = self.frame_seq.wrapping_add(1);
            if self.rows > 2 {
                self.render_input_row(2);
                self.row_modified_seq[2] = self.frame_seq;
            }
        }
    }

    pub fn apply_input_paste(&mut self, data: &[u8]) {
        let preview = String::from_utf8_lossy(data);
        let snippet: String = preview.chars().take(64).collect();
        self.apply_input_text(&format!("[paste:{}B:{snippet}]", data.len()));
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.cols = cols;
        self.rows = rows;
        self.frame_seq = self.frame_seq.wrapping_add(1);
        self.last_snapshot_seq = self.frame_seq;
        self.row_modified_seq = vec![self.frame_seq; usize::from(rows)];
        self.populate_scrollback();
        self.render_full_grid();
    }

    pub fn respawn(&mut self) {
        self.terminal_ref.incarnation = Incarnation(self.terminal_ref.incarnation.0 + 1);
        self.state = TerminalState::Running;
        self.frame_seq = 1;
        self.last_snapshot_seq = 1;
        self.row_modified_seq = vec![1; usize::from(self.rows)];
        self.event_seq = 0;
        self.tick = 0;
        self.last_input.clear();
        self.render_full_grid();
    }

    pub fn apply_signal(&mut self, signal: SignalKind) {
        if matches!(
            signal,
            SignalKind::SigTerm | SignalKind::SigKill | SignalKind::SigInt
        ) {
            let sig_num = match signal {
                SignalKind::SigInt => 2,
                SignalKind::SigKill => 9,
                SignalKind::SigTerm => 15,
                _ => 15,
            };
            self.state = TerminalState::Exited {
                exit_code: None,
                signal: Some(sig_num),
            };
        }
    }

    pub fn scrollback_page(&self, anchor: ScrollbackAnchor, limit: u16) -> Message {
        let total = self.scrollback.len();
        let earliest_line_id = 1u64;
        let next_line_id = earliest_line_id + (total as u64);
        let limit_usize = usize::from(limit);
        let mut flags_bits = 0u16;

        let (start, end) = match anchor {
            ScrollbackAnchor::OffsetFromBottom(off) => {
                let clamped = (off as usize).min(total);
                let end = total.saturating_sub(clamped);
                let start = end.saturating_sub(limit_usize);
                (start, end)
            }
            ScrollbackAnchor::BeforeLineId(line_id) => {
                if line_id <= earliest_line_id {
                    (0, 0)
                } else {
                    let clamped_end = line_id.min(next_line_id);
                    let end = (clamped_end - earliest_line_id) as usize;
                    let start = end.saturating_sub(limit_usize);
                    (start, end)
                }
            }
            ScrollbackAnchor::FromLineId(line_id) => {
                if line_id >= next_line_id {
                    (total, total)
                } else {
                    let start = line_id.saturating_sub(earliest_line_id) as usize;
                    let end = (start + limit_usize).min(total);
                    (start, end)
                }
            }
        };

        let rows = self.scrollback[start..end].to_vec();
        if start > 0 {
            flags_bits |= ScrollbackPageFlags::HAS_MORE_OLDER;
        }
        let first_line_id = if rows.is_empty() {
            0
        } else {
            earliest_line_id + (start as u64)
        };
        let offset_from_bottom = (total.saturating_sub(end)) as u32;

        Message::ScrollbackPage {
            terminal_ref: self.terminal_ref,
            total_lines: total as u32,
            offset_from_bottom,
            history_epoch: 1,
            earliest_line_id,
            first_line_id,
            truncated_lines: 0,
            flags: ScrollbackPageFlags(flags_bits),
            cols: self.cols,
            rows,
        }
    }

    pub fn id(&self) -> TerminalId {
        self.terminal_ref.terminal_id
    }
}
