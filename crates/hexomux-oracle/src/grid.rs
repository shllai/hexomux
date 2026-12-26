use ghostty_vt::render::{CellIterator, CursorVisualStyle, RowIterator};
use ghostty_vt::screen::{CellContentTag, CellWide, Screen};
use ghostty_vt::style::{PaletteIndex, RgbColor, Style, StyleColor, Underline};
use ghostty_vt::terminal::Mode as TermMode;
use ghostty_vt::{RenderState, Terminal, TerminalOptions};
use hexomux_proto::{
    Cell, CellAttrs, CellContent, CellStyle, CellWidth, Color, CursorShape, CursorState, GridRow,
    Message, RowFlags, ScreenKind, TerminalModes, TerminalRef, MAX_GRAPHEME_BYTES,
};

/// Reconstructed grid state assembled purely from Wire Protocol v1 `GRID_SNAPSHOT` and `GRID_UPDATE`
/// frames, enforcing all protocol sequencing invariants.
#[derive(Debug, Clone)]
pub struct WireGrid {
    pub terminal_ref: Option<TerminalRef>,
    pub frame_seq: u64,
    pub cols: u16,
    pub rows: u16,
    pub screen: ScreenKind,
    pub cursor: CursorState,
    pub modes: TerminalModes,
    pub title: String,
    pub scrollback_lines: u32,
    pub rows_data: Vec<GridRow>,
    pub snapshots_received: u64,
    pub updates_received: u64,
}

impl Default for WireGrid {
    fn default() -> Self {
        Self {
            terminal_ref: None,
            frame_seq: 0,
            cols: 0,
            rows: 0,
            screen: ScreenKind::Normal,
            cursor: CursorState {
                col: 0,
                row: 0,
                visible: true,
                shape: CursorShape::Block,
                blinking: false,
            },
            modes: TerminalModes::NONE,
            title: String::new(),
            scrollback_lines: 0,
            rows_data: Vec::new(),
            snapshots_received: 0,
            updates_received: 0,
        }
    }
}

impl WireGrid {
    pub fn apply(&mut self, msg: &Message) -> Result<(), String> {
        match msg {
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
                if *frame_seq == 0 {
                    return Err("GRID_SNAPSHOT had frame_seq == 0".into());
                }
                if self.terminal_ref == Some(*terminal_ref) && *frame_seq < self.frame_seq {
                    return Err(format!(
                        "GRID_SNAPSHOT frame_seq regressed: {} < {}",
                        frame_seq, self.frame_seq
                    ));
                }
                if rows_data.len() != usize::from(*rows) {
                    return Err(format!(
                        "GRID_SNAPSHOT row count mismatch: {} != {}",
                        rows_data.len(),
                        rows
                    ));
                }
                for (y, row) in rows_data.iter().enumerate() {
                    if row.cells.len() != usize::from(*cols) {
                        return Err(format!(
                            "GRID_SNAPSHOT row {y} col count mismatch: {} != {}",
                            row.cells.len(),
                            cols
                        ));
                    }
                }
                self.terminal_ref = Some(*terminal_ref);
                self.frame_seq = *frame_seq;
                self.cols = *cols;
                self.rows = *rows;
                self.screen = *screen;
                self.cursor = *cursor;
                self.modes = *modes;
                self.title = title.clone();
                self.scrollback_lines = *scrollback_lines;
                self.rows_data = rows_data.clone();
                self.snapshots_received += 1;
                Ok(())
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
                if self.terminal_ref != Some(*terminal_ref) {
                    return Err(format!(
                        "GRID_UPDATE received for {:?} while holding {:?}",
                        terminal_ref, self.terminal_ref
                    ));
                }
                if *base_seq != self.frame_seq {
                    return Err(format!(
                        "GRID_UPDATE base_seq mismatch: expected {}, got {base_seq} (frame_seq={frame_seq})",
                        self.frame_seq
                    ));
                }
                if *frame_seq <= *base_seq {
                    return Err(format!(
                        "GRID_UPDATE frame_seq {frame_seq} <= base_seq {base_seq}"
                    ));
                }
                if *cols != self.cols || *rows != self.rows {
                    return Err(format!(
                        "GRID_UPDATE changed grid dims {}x{} -> {}x{} without snapshot",
                        self.cols, self.rows, cols, rows
                    ));
                }
                if *screen != self.screen {
                    return Err(format!(
                        "GRID_UPDATE switched screen {:?} -> {:?} without atomic snapshot",
                        self.screen, screen
                    ));
                }
                for dr in dirty_rows {
                    let y = usize::from(dr.row_index);
                    if y >= self.rows_data.len() {
                        return Err(format!(
                            "GRID_UPDATE dirty row index {y} out of bounds (rows={})",
                            self.rows
                        ));
                    }
                    if dr.row.cells.len() != usize::from(*cols) {
                        return Err(format!(
                            "GRID_UPDATE dirty row {y} col count {} != {cols}",
                            dr.row.cells.len()
                        ));
                    }
                    self.rows_data[y] = dr.row.clone();
                }
                self.frame_seq = *frame_seq;
                self.cursor = *cursor;
                self.modes = *modes;
                if let Some(t) = title {
                    self.title = t.clone();
                }
                self.scrollback_lines = *scrollback_lines;
                self.updates_received += 1;
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Plain text of row `y` (skipping wide spacer tails, rendering Empty as space) with trailing
    /// spaces trimmed for readable sentinel checks.
    pub fn row_text_trimmed(&self, y: usize) -> String {
        let Some(row) = self.rows_data.get(y) else {
            return String::new();
        };
        let mut s = String::new();
        for cell in &row.cells {
            if cell.width == CellWidth::SpacerTail {
                continue;
            }
            match &cell.content {
                CellContent::Empty => s.push(' '),
                CellContent::Char(c) => s.push(*c),
                CellContent::Grapheme(g) => s.push_str(g),
            }
        }
        s.trim_end().to_owned()
    }

    /// Check if any visible row contains `needle`.
    pub fn contains_text(&self, needle: &str) -> bool {
        (0..self.rows_data.len()).any(|y| self.row_text_trimmed(y).contains(needle))
    }
}

/// Independent reference VT model fed the exact raw VT stream for differential comparison against
/// the daemon's wire-reconstructed [`WireGrid`].
pub struct ReferenceVt {
    term: Terminal,
    rs: RenderState,
    rows_iter: RowIterator,
    cells_iter: CellIterator,
}

impl ReferenceVt {
    pub fn new(cols: u16, rows: u16) -> Result<Self, String> {
        let mut term = Terminal::new(TerminalOptions {
            cols,
            rows,
            max_scrollback: 16 * 1024 * 1024,
        })
        .map_err(|e| format!("ref Terminal::new failed: {e}"))?;
        let _ = term.set_mode(TermMode::GRAPHEME_CLUSTER, true);
        let rs = RenderState::new().map_err(|e| format!("ref RenderState::new failed: {e}"))?;
        let rows_iter =
            RowIterator::new().map_err(|e| format!("ref RowIterator::new failed: {e}"))?;
        let cells_iter =
            CellIterator::new().map_err(|e| format!("ref CellIterator::new failed: {e}"))?;
        Ok(Self {
            term,
            rs,
            rows_iter,
            cells_iter,
        })
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        self.term.vt_write(bytes);
    }

    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<(), String> {
        self.term
            .resize(cols, rows, 0, 0)
            .map_err(|e| format!("ref resize failed: {e}"))
    }

    pub fn snapshot(&mut self) -> Result<WireGrid, String> {
        let snap = self
            .rs
            .update(&self.term)
            .map_err(|e| format!("ref rs.update failed: {e}"))?;
        let cols = snap.cols().map_err(|e| e.to_string())?;
        let rows = snap.rows().map_err(|e| e.to_string())?;
        let screen = match self.term.active_screen().map_err(|e| e.to_string())? {
            Screen::Primary => ScreenKind::Normal,
            Screen::Alternate => ScreenKind::Alternate,
        };
        let c = snap.cursor().map_err(|e| e.to_string())?;
        let (cx, cy, in_vp) = match c.viewport {
            Some(vp) => (vp.x, vp.y, true),
            None => (0, 0, false),
        };
        let cursor = CursorState {
            col: cx,
            row: cy,
            visible: c.visible && in_vp,
            shape: match c.visual_style {
                CursorVisualStyle::Block => CursorShape::Block,
                CursorVisualStyle::Underline => CursorShape::Underline,
                CursorVisualStyle::Bar => CursorShape::Bar,
                CursorVisualStyle::BlockHollow => CursorShape::HollowBlock,
                _ => CursorShape::Block,
            },
            blinking: c.blinking,
        };

        let mut rows_data = Vec::with_capacity(usize::from(rows));
        let mut gbuf = String::with_capacity(64);
        {
            let mut ri = self.rows_iter.update(&snap).map_err(|e| e.to_string())?;
            while let Some(row) = ri.next() {
                let raw_row = row.raw_row().map_err(|e| e.to_string())?;
                let mut rflags = 0u8;
                if raw_row.is_wrapped().unwrap_or(false) {
                    rflags |= RowFlags::WRAPPED;
                }
                let mut cells = Vec::with_capacity(usize::from(cols));
                let mut ci = self.cells_iter.update(row).map_err(|e| e.to_string())?;
                while let Some(cell) = ci.next() {
                    let raw = cell.raw_cell().map_err(|e| e.to_string())?;
                    let width = match raw.wide().unwrap_or(CellWide::Narrow) {
                        CellWide::Narrow => CellWidth::Normal,
                        CellWide::Wide => CellWidth::Wide,
                        CellWide::SpacerTail => CellWidth::SpacerTail,
                        CellWide::SpacerHead => CellWidth::SpacerHead,
                    };
                    let mut style = if cell.has_styling().unwrap_or(false) {
                        cell.style().map(map_style).unwrap_or_default()
                    } else {
                        CellStyle::default()
                    };
                    let content = match raw.content_tag().unwrap_or(CellContentTag::Codepoint) {
                        CellContentTag::Codepoint => {
                            let cp = raw.codepoint().unwrap_or(0);
                            if cp == 0 {
                                CellContent::Empty
                            } else {
                                char::from_u32(cp).map_or(CellContent::Empty, CellContent::Char)
                            }
                        }
                        CellContentTag::CodepointGrapheme => {
                            gbuf.clear();
                            if cell.graphemes_utf8(&mut gbuf).is_ok() && !gbuf.is_empty() {
                                let bounded = truncate_utf8(&gbuf, MAX_GRAPHEME_BYTES);
                                let mut it = bounded.chars();
                                match (it.next(), it.next()) {
                                    (None, _) => CellContent::Empty,
                                    (Some(ch), None) => CellContent::Char(ch),
                                    (Some(_), Some(_)) => CellContent::Grapheme(bounded),
                                }
                            } else {
                                CellContent::Empty
                            }
                        }
                        CellContentTag::BgColorPalette => {
                            if let Ok(PaletteIndex(i)) = raw.bg_color_palette() {
                                style.bg = Color::Indexed(i);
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
                rows_data.push(GridRow {
                    flags: RowFlags(rflags),
                    cells,
                });
            }
        }
        snap.clean().map_err(|e| e.to_string())?;

        Ok(WireGrid {
            terminal_ref: None,
            frame_seq: 1,
            cols,
            rows,
            screen,
            cursor,
            modes: extract_modes(&self.term, screen),
            title: self.term.title().unwrap_or("").to_owned(),
            scrollback_lines: self.term.scrollback_rows().unwrap_or(0) as u32,
            rows_data,
            snapshots_received: 1,
            updates_received: 0,
        })
    }
}

/// Strictly compare two grids cell-by-cell, row flags, cursor, screen kind, and modes.
pub fn assert_grids_equal(
    label: &str,
    actual: &WireGrid,
    expected: &WireGrid,
) -> Result<(), String> {
    if actual.cols != expected.cols || actual.rows != expected.rows {
        return Err(format!(
            "[{label}] dims mismatch: actual {}x{} != expected {}x{}",
            actual.cols, actual.rows, expected.cols, expected.rows
        ));
    }
    if actual.screen != expected.screen {
        return Err(format!(
            "[{label}] screen mismatch: actual {:?} != expected {:?}",
            actual.screen, expected.screen
        ));
    }
    if actual.cursor != expected.cursor {
        return Err(format!(
            "[{label}] cursor mismatch: actual {:?} != expected {:?}",
            actual.cursor, expected.cursor
        ));
    }
    if actual.modes != expected.modes {
        return Err(format!(
            "[{label}] modes mismatch: actual 0x{:08x} != expected 0x{:08x}",
            actual.modes.0, expected.modes.0
        ));
    }
    for y in 0..usize::from(expected.rows) {
        let arow = &actual.rows_data[y];
        let erow = &expected.rows_data[y];
        if arow.flags != erow.flags {
            return Err(format!(
                "[{label}] row {y} flags mismatch: actual {:?} != expected {:?}",
                arow.flags, erow.flags
            ));
        }
        for x in 0..usize::from(expected.cols) {
            if arow.cells[x] != erow.cells[x] {
                return Err(format!(
                    "[{label}] cell ({x},{y}) mismatch:\n  actual:   {:?}\n  expected: {:?}",
                    arow.cells[x], erow.cells[x]
                ));
            }
        }
    }
    Ok(())
}

fn map_style(st: Style) -> CellStyle {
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
        fg: map_color(st.fg_color),
        bg: map_color(st.bg_color),
        underline_color: map_color(st.underline_color),
        attrs: CellAttrs(attrs),
        hyperlink_id: 0,
    }
}

fn map_color(c: StyleColor) -> Color {
    match c {
        StyleColor::None => Color::Default,
        StyleColor::Palette(PaletteIndex(i)) => Color::Indexed(i),
        StyleColor::Rgb(RgbColor { r, g, b }) => Color::Rgb(r, g, b),
    }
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
