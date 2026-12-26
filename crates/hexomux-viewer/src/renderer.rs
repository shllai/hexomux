use hexomux_proto::{
    CellAttrs, CellContent, CellWidth, Color, CursorShape, ScreenKind, TerminalEvent,
    TerminalModes, TerminalRef,
};

use crate::canvas::{PixelBuffer, Rect};
use crate::font::{
    draw_bitmap_8x16, draw_grapheme_reference, draw_ui_text, draw_unknown_narrow,
    draw_wide_char_reference, glyph_8x16, CELL_H, CELL_W,
};
use crate::palette::{resolve_color, Rgb, Theme};
use crate::state::{GridPresentation, TerminalBuffer, ViewerMode, ViewerState};

/// Maximum number of terminal tiles displayed simultaneously per page in multi-terminal view.
pub const MAX_TILES_PER_PAGE: usize = 16;
pub(crate) const TOOLBAR_H: i32 = 30;
pub(crate) const INSPECTOR_W: i32 = 316;
pub(crate) const TILE_HEADER_H: i32 = 20;

/// Clickable inspector toolbar action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolbarAction {
    TogglePlay,
    StepBack,
    StepForward,
    ToggleDirty,
    ToggleWidths,
    ToggleSyncGate,
    ToggleMultiView,
    ToggleInspector,
}

/// Interactive hit rectangle for one rendered terminal tile.
#[derive(Debug, Clone, Copy)]
pub struct TileHit {
    pub terminal_ref: TerminalRef,
    pub tile_rect: Rect,
    pub grid_clip: Rect,
    pub origin_x: i32,
    pub origin_y: i32,
    pub cell_w: i32,
    pub cell_h: i32,
    pub cols: u16,
    pub rows: u16,
}

impl TileHit {
    /// Map a pixel coordinate `(px, py)` inside this tile to a `(col, row)` cell if in bounds.
    pub fn pixel_to_cell(&self, px: i32, py: i32) -> Option<(u16, u16)> {
        if !self.grid_clip.contains(px, py) || self.cell_w <= 0 || self.cell_h <= 0 {
            return None;
        }
        let col = (px - self.origin_x) / self.cell_w;
        let row = (py - self.origin_y) / self.cell_h;
        if col >= 0 && row >= 0 && col < i32::from(self.cols) && row < i32::from(self.rows) {
            Some((col as u16, row as u16))
        } else {
            None
        }
    }
}

/// Hit-test map produced by [`render_viewer_frame`].
#[derive(Debug, Clone, Default)]
pub struct LayoutHitMap {
    pub buttons: Vec<(Rect, ToolbarAction)>,
    pub tiles: Vec<TileHit>,
}

/// Options controlling the software reference renderer and inspector overlays.
#[derive(Debug, Clone)]
pub struct RenderOptions {
    /// Integer pixel scale for terminal cell glyphs (`1` = 8x16 px, `2` = 16x32 px).
    pub scale: u32,
    /// Highlight rows dirtied by the current frame (gutter bar + subtle row tint).
    pub show_dirty_rows: bool,
    /// Highlight wide CJK spans, `SpacerTail`, `SpacerHead` wrap padding, graphemes, and soft wraps.
    pub show_width_overlay: bool,
    /// Render terminal cursor shapes (`Block`, `Underline`, `Bar`, `HollowBlock`).
    pub show_cursor: bool,
    /// Current blink phase for blinking cursors (`true` = visible).
    pub cursor_blink_on: bool,
    /// Honor DEC mode 2026 (`TerminalModes::SYNCHRONIZED_OUTPUT`) redraw gating.
    pub respect_sync_output: bool,
    /// Display the right-hand inspector metadata and cell details panel.
    pub show_inspector: bool,
    /// Render multiple terminals in a tiled grid when more than one terminal exists.
    pub multi_view: bool,
    /// Zero-based page index when paginating > `MAX_TILES_PER_PAGE` terminals in multi-view.
    pub tile_page: usize,
    /// Currently hovered or pinned cell `(col, row)` in the focused terminal.
    pub inspected_cell: Option<(u16, u16)>,
    /// Playback state indicator shown in the toolbar.
    pub playing: bool,
    /// Live interactive keyboard forwarding mode indicator.
    pub input_mode: bool,
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            scale: 1,
            show_dirty_rows: false,
            show_width_overlay: false,
            show_cursor: true,
            cursor_blink_on: true,
            respect_sync_output: true,
            show_inspector: true,
            multi_view: true,
            tile_page: 0,
            inspected_cell: None,
            playing: false,
            input_mode: false,
        }
    }
}

/// Render a single [`TerminalBuffer`] grid at `(origin_x, origin_y)` strictly clipped to `clip`.
///
/// No pixel outside `clip` (or outside `buf.bounds()`) is ever modified.
#[allow(clippy::too_many_arguments)]
pub fn render_terminal_grid(
    term: &TerminalBuffer,
    origin_x: i32,
    origin_y: i32,
    clip: Rect,
    opts: &RenderOptions,
    theme: &Theme,
    is_focused: bool,
    buf: &mut PixelBuffer,
) {
    let grid = term.presented(opts.respect_sync_output);
    render_grid_presentation(grid, origin_x, origin_y, clip, opts, theme, is_focused, buf);
}

/// Render a [`GridPresentation`] directly with strict viewport clipping.
#[allow(clippy::too_many_arguments)]
pub fn render_grid_presentation(
    grid: &GridPresentation,
    origin_x: i32,
    origin_y: i32,
    clip: Rect,
    opts: &RenderOptions,
    theme: &Theme,
    is_focused: bool,
    buf: &mut PixelBuffer,
) {
    let s = opts.scale.max(1) as i32;
    let cell_w = CELL_W * s;
    let cell_h = CELL_H * s;
    let grid_rect = Rect::new(
        origin_x,
        origin_y,
        i32::from(grid.cols) * cell_w,
        i32::from(grid.rows) * cell_h,
    );
    let eff_clip = grid_rect.intersect(clip).intersect(buf.bounds());
    if eff_clip.is_empty() {
        return;
    }

    let reverse_video = (grid.modes.0 & TerminalModes::REVERSE_VIDEO) != 0;
    let (base_fg, base_bg) = if reverse_video {
        (theme.default_bg, theme.default_fg)
    } else {
        (theme.default_fg, theme.default_bg)
    };

    buf.fill_rect_clipped(eff_clip, base_bg, eff_clip);

    for (r_idx, row) in grid.rows_data.iter().enumerate() {
        let r = r_idx as u16;
        let ry = origin_y + (r_idx as i32) * cell_h;
        if ry >= eff_clip.bottom() || ry + cell_h <= eff_clip.y {
            continue;
        }

        // Pass 1: cell backgrounds.
        for (c_idx, cell) in row.cells.iter().enumerate() {
            let cx = origin_x + (c_idx as i32) * cell_w;
            if cx >= eff_clip.right() || cx + cell_w <= eff_clip.x {
                continue;
            }
            let (fg, bg) = resolve_cell_colors(
                cell.style.fg,
                cell.style.bg,
                cell.style.attrs,
                base_fg,
                base_bg,
            );
            let _ = fg;
            if bg != base_bg {
                buf.fill_rect_clipped(Rect::new(cx, ry, cell_w, cell_h), bg, eff_clip);
            }
        }

        // Pass 2: foreground glyphs, decorations, and width overlays.
        for (c_idx, cell) in row.cells.iter().enumerate() {
            let cx = origin_x + (c_idx as i32) * cell_w;
            let span_cols = if cell.width == CellWidth::Wide { 2 } else { 1 };
            let span_w = span_cols * cell_w;
            if cx >= eff_clip.right() || cx + span_w <= eff_clip.x {
                continue;
            }
            let span_clip = Rect::new(cx, ry, span_w, cell_h).intersect(eff_clip);
            if span_clip.is_empty() {
                continue;
            }

            let (mut fg, bg) = resolve_cell_colors(
                cell.style.fg,
                cell.style.bg,
                cell.style.attrs,
                base_fg,
                base_bg,
            );
            let attrs = cell.style.attrs.0;
            let bold = (attrs & CellAttrs::BOLD) != 0;
            let faint = (attrs & CellAttrs::FAINT) != 0;
            let italic = (attrs & CellAttrs::ITALIC) != 0;
            let invisible = (attrs & CellAttrs::INVISIBLE) != 0;
            if faint {
                fg = fg.faint_toward(bg);
            }

            match cell.width {
                CellWidth::SpacerTail => {
                    if opts.show_width_overlay {
                        // Subtle bottom-right corner mark indicating SpacerTail continuation cell.
                        buf.fill_rect_clipped(
                            Rect::new(cx + cell_w - 2 * s, ry + cell_h - 2 * s, 2 * s, 2 * s),
                            theme.spacer_tail_overlay,
                            span_clip,
                        );
                    }
                    continue;
                }
                CellWidth::SpacerHead => {
                    if opts.show_width_overlay {
                        // Distinct diagonal hatch + border marking end-of-row SpacerHead wrap padding.
                        buf.blend_rect_clipped(
                            Rect::new(cx, ry, cell_w, cell_h),
                            theme.spacer_head_overlay,
                            56,
                            span_clip,
                        );
                        buf.stroke_rect_clipped(
                            Rect::new(cx, ry, cell_w, cell_h),
                            theme.spacer_head_overlay,
                            span_clip,
                        );
                        for d in 0..cell_w.min(cell_h) {
                            buf.set_pixel_clipped(
                                cx + d,
                                ry + d,
                                theme.spacer_head_overlay,
                                span_clip,
                            );
                        }
                    }
                    continue;
                }
                CellWidth::Normal | CellWidth::Wide => {}
            }

            if !invisible {
                draw_cell_glyph(
                    buf,
                    cx,
                    ry,
                    &cell.content,
                    cell.width == CellWidth::Wide,
                    fg,
                    bg,
                    s,
                    bold,
                    italic,
                    span_clip,
                );

                // SGR text decorations
                let ul_color = resolve_color(cell.style.underline_color, fg);
                let has_explicit_ul =
                    draw_underlines(buf, cx, ry, span_w, s, attrs, ul_color, span_clip);

                if (attrs & CellAttrs::STRIKETHROUGH) != 0 {
                    buf.fill_rect_clipped(
                        Rect::new(cx, ry + (CELL_H / 2) * s, span_w, s),
                        fg,
                        span_clip,
                    );
                }
                if (attrs & CellAttrs::OVERLINE) != 0 {
                    buf.fill_rect_clipped(Rect::new(cx, ry, span_w, s), fg, span_clip);
                }
                if !has_explicit_ul && cell.style.hyperlink_id != 0 {
                    draw_dotted_line(
                        buf,
                        cx,
                        ry + 15 * s,
                        span_w,
                        s,
                        theme.hyperlink_accent,
                        span_clip,
                    );
                }
            }

            if opts.show_width_overlay {
                if cell.width == CellWidth::Wide {
                    buf.fill_rect_clipped(
                        Rect::new(cx, ry, span_w, s),
                        theme.wide_overlay,
                        span_clip,
                    );
                    buf.fill_rect_clipped(
                        Rect::new(cx, ry + cell_h - s, span_w, s),
                        theme.wide_overlay,
                        span_clip,
                    );
                }
                if matches!(cell.content, CellContent::Grapheme(_)) {
                    buf.fill_rect_clipped(
                        Rect::new(cx + span_w - 3 * s, ry + s, 2 * s, 2 * s),
                        theme.grapheme_overlay,
                        span_clip,
                    );
                }
            }
        }

        // Dirty-row highlight overlay (gutter bar + subtle row tint).
        // When the caller provides left margin inside `clip`, place the gutter bar in the
        // margin so column 0 glyphs remain completely unobstructed.
        if opts.show_dirty_rows && grid.is_dirty_row(r) {
            let row_rect = Rect::new(origin_x, ry, i32::from(grid.cols) * cell_w, cell_h);
            buf.blend_rect_clipped(row_rect, theme.dirty_tint, 34, eff_clip);
            let gutter_w = (3 * s).min(cell_w);
            let margin_x = origin_x - gutter_w - s;
            if margin_x >= clip.x {
                buf.fill_rect_clipped(
                    Rect::new(margin_x, ry, gutter_w, cell_h),
                    theme.dirty_gutter,
                    clip,
                );
            } else {
                buf.fill_rect_clipped(
                    Rect::new(origin_x, ry, gutter_w, cell_h),
                    theme.dirty_gutter,
                    eff_clip,
                );
            }
        }

        // Soft-wrap indicator on the right edge when width overlay is enabled
        if opts.show_width_overlay && row.flags.is_wrapped() {
            let right_x = origin_x + i32::from(grid.cols) * cell_w - (3 * s).min(cell_w);
            buf.fill_rect_clipped(
                Rect::new(right_x, ry, (3 * s).min(cell_w), cell_h),
                theme.wrap_overlay,
                eff_clip,
            );
        }
    }

    // Cursor rendering
    if opts.show_cursor
        && grid.cursor.visible
        && (!grid.cursor.blinking || opts.cursor_blink_on)
        && grid.cursor.col < grid.cols
        && grid.cursor.row < grid.rows
    {
        let cur_cell = grid.cell_at(grid.cursor.col, grid.cursor.row);
        let cur_cols = if cur_cell.is_some_and(|c| c.width == CellWidth::Wide) {
            2
        } else {
            1
        };
        let cx = origin_x + i32::from(grid.cursor.col) * cell_w;
        let cy = origin_y + i32::from(grid.cursor.row) * cell_h;
        let cw = cur_cols * cell_w;
        let cur_rect = Rect::new(cx, cy, cw, cell_h);
        let cur_clip = cur_rect.intersect(eff_clip);

        match grid.cursor.shape {
            CursorShape::Block => {
                buf.fill_rect_clipped(cur_rect, theme.cursor_bg, cur_clip);
                if let Some(cell) = cur_cell {
                    let attrs = cell.style.attrs.0;
                    if (attrs & CellAttrs::INVISIBLE) == 0
                        && matches!(cell.width, CellWidth::Normal | CellWidth::Wide)
                    {
                        draw_cell_glyph(
                            buf,
                            cx,
                            cy,
                            &cell.content,
                            cell.width == CellWidth::Wide,
                            theme.cursor_fg,
                            theme.cursor_bg,
                            s,
                            (attrs & CellAttrs::BOLD) != 0,
                            (attrs & CellAttrs::ITALIC) != 0,
                            cur_clip,
                        );
                    }
                }
            }
            CursorShape::Underline => {
                let h = (2 * s).min(cell_h);
                buf.fill_rect_clipped(
                    Rect::new(cx, cy + cell_h - h, cw, h),
                    theme.cursor_bg,
                    cur_clip,
                );
            }
            CursorShape::Bar => {
                let w = (2 * s).min(cell_w);
                buf.fill_rect_clipped(Rect::new(cx, cy, w, cell_h), theme.cursor_bg, cur_clip);
            }
            CursorShape::HollowBlock => {
                for t in 0..s {
                    buf.stroke_rect_clipped(cur_rect.inset(t), theme.cursor_bg, cur_clip);
                }
            }
        }
    }

    // Inspected cell highlight outline on the focused terminal
    if is_focused {
        if let Some((ic, ir)) = opts.inspected_cell {
            if ic < grid.cols && ir < grid.rows {
                let span_cols = if grid
                    .cell_at(ic, ir)
                    .is_some_and(|c| c.width == CellWidth::Wide)
                {
                    2
                } else {
                    1
                };
                let rect = Rect::new(
                    origin_x + i32::from(ic) * cell_w,
                    origin_y + i32::from(ir) * cell_h,
                    span_cols * cell_w,
                    cell_h,
                );
                buf.stroke_rect_clipped(rect, theme.inspect_outline, eff_clip);
            }
        }
    }
}

pub(crate) fn resolve_cell_colors(
    fg_raw: Color,
    bg_raw: Color,
    attrs: CellAttrs,
    base_fg: Rgb,
    base_bg: Rgb,
) -> (Rgb, Rgb) {
    let fg = resolve_color(fg_raw, base_fg);
    let bg = resolve_color(bg_raw, base_bg);
    if (attrs.0 & CellAttrs::INVERSE) != 0 {
        (bg, fg)
    } else {
        (fg, bg)
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_cell_glyph(
    buf: &mut PixelBuffer,
    x: i32,
    y: i32,
    content: &CellContent,
    is_wide: bool,
    fg: Rgb,
    bg: Rgb,
    scale: i32,
    bold: bool,
    italic: bool,
    clip: Rect,
) {
    match content {
        CellContent::Empty => {}
        CellContent::Char(ch) => {
            if is_wide {
                draw_wide_char_reference(buf, x, y, *ch, fg, bg, scale, bold, clip);
            } else if let Some(glyph) = glyph_8x16(*ch) {
                draw_bitmap_8x16(buf, x, y, &glyph, fg, scale, bold, italic, clip);
            } else {
                draw_unknown_narrow(buf, x, y, fg, scale, clip);
            }
        }
        CellContent::Grapheme(g) => {
            draw_grapheme_reference(buf, x, y, g, is_wide, fg, bg, scale, bold, italic, clip);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_underlines(
    buf: &mut PixelBuffer,
    x: i32,
    y: i32,
    w: i32,
    s: i32,
    attrs: u16,
    color: Rgb,
    clip: Rect,
) -> bool {
    if (attrs & CellAttrs::UNDERLINE_CURLY) != 0 {
        // 4-pixel period sinusoidal curly wave along rows 13..=15.
        for dx in 0..(w / s) {
            let phase = match dx % 4 {
                0 => 14,
                1 => 13,
                2 => 14,
                _ => 15,
            };
            buf.fill_rect_clipped(Rect::new(x + dx * s, y + phase * s, s, s), color, clip);
        }
        true
    } else if (attrs & CellAttrs::UNDERLINE_DOUBLE) != 0 {
        buf.fill_rect_clipped(Rect::new(x, y + 13 * s, w, s), color, clip);
        buf.fill_rect_clipped(Rect::new(x, y + 15 * s, w, s), color, clip);
        true
    } else if (attrs & CellAttrs::UNDERLINE_DOTTED) != 0 {
        draw_dotted_line(buf, x, y + 14 * s, w, s, color, clip);
        true
    } else if (attrs & CellAttrs::UNDERLINE_DASHED) != 0 {
        let mut dx = 0;
        while dx < w {
            let dash = (3 * s).min(w - dx);
            buf.fill_rect_clipped(Rect::new(x + dx, y + 14 * s, dash, s), color, clip);
            dx += 5 * s;
        }
        true
    } else if (attrs & CellAttrs::UNDERLINE_SINGLE) != 0 {
        buf.fill_rect_clipped(Rect::new(x, y + 14 * s, w, s), color, clip);
        true
    } else {
        false
    }
}

fn draw_dotted_line(buf: &mut PixelBuffer, x: i32, y: i32, w: i32, s: i32, color: Rgb, clip: Rect) {
    let mut dx = 0;
    while dx < w {
        buf.fill_rect_clipped(Rect::new(x + dx, y, s, s), color, clip);
        dx += 2 * s;
    }
}

/// Render the full viewer frame (toolbar + single/multi terminal viewport + optional inspector panel).
pub fn render_viewer_frame(
    state: &ViewerState,
    opts: &RenderOptions,
    theme: &Theme,
    buf: &mut PixelBuffer,
) -> LayoutHitMap {
    render_viewer_frame_with_max_tiles(state, opts, theme, MAX_TILES_PER_PAGE, buf)
}

/// Render the full viewer frame allowing up to `max_tiles_per_page` simultaneous tiled terminals.
pub fn render_viewer_frame_with_max_tiles(
    state: &ViewerState,
    opts: &RenderOptions,
    theme: &Theme,
    max_tiles_per_page: usize,
    buf: &mut PixelBuffer,
) -> LayoutHitMap {
    let max_tiles = max_tiles_per_page.max(1);
    let mut hit = LayoutHitMap::default();
    let full = buf.bounds();
    buf.clear(theme.canvas_bg);

    // 1. Top Toolbar
    let toolbar_rect = Rect::new(0, 0, full.w, TOOLBAR_H.min(full.h));
    render_toolbar(state, opts, theme, toolbar_rect, buf, &mut hit);

    let body_y = toolbar_rect.bottom();
    let body_h = (full.h - body_y).max(0);
    if body_h <= 0 {
        return hit;
    }

    // 2. Optional Right-Hand Inspector Panel
    let show_inspector = opts.show_inspector && full.w >= INSPECTOR_W + 240;
    let viewport_w = if show_inspector {
        full.w - INSPECTOR_W
    } else {
        full.w
    };
    let viewport_rect = Rect::new(0, body_y, viewport_w, body_h);
    if show_inspector {
        let insp_rect = Rect::new(viewport_w, body_y, INSPECTOR_W, body_h);
        render_inspector_panel(state, opts, theme, insp_rect, buf);
    }

    // 3. Terminal Viewport (Single or Multi-Terminal Tiled)
    let terminals = state.ordered_terminals();
    if terminals.is_empty() {
        let msg = match &state.mode {
            ViewerMode::Replay { source } => {
                format!("Replay '{source}': step forward to first grid frame (Right / Space)")
            }
            ViewerMode::Live { socket, .. } => {
                format!("Connected to {socket} — waiting for initial GRID_SNAPSHOT...")
            }
        };
        draw_ui_text(
            buf,
            viewport_rect.x + 16,
            viewport_rect.y + 20,
            &msg,
            theme.hud_muted,
            viewport_rect,
        );
        return hit;
    }

    let focused_ref = state.focused_buffer().map(|b| b.terminal_ref);
    let use_multi = opts.multi_view && terminals.len() > 1;

    if use_multi {
        let total_pages = terminals.len().div_ceil(max_tiles).max(1);
        let page = opts.tile_page.min(total_pages - 1);
        let start = page * max_tiles;
        let end = (start + max_tiles).min(terminals.len());
        let page_terms = &terminals[start..end];

        let (grid_cols, grid_rows) = compute_tile_grid_for(page_terms.len());
        let pad = 6;
        let inner = viewport_rect.inset(pad);
        let tile_w = ((inner.w - pad * (grid_cols - 1)) / grid_cols).max(1);
        let tile_h = ((inner.h - pad * (grid_rows - 1)) / grid_rows).max(1);

        for (i, term) in page_terms.iter().enumerate() {
            let tc = (i as i32) % grid_cols;
            let tr = (i as i32) / grid_cols;
            let tx = inner.x + tc * (tile_w + pad);
            let ty = inner.y + tr * (tile_h + pad);
            let tile_rect = Rect::new(tx, ty, tile_w, tile_h).intersect(viewport_rect);
            let is_focused = Some(term.terminal_ref) == focused_ref;
            if let Some(tile_hit) =
                render_terminal_tile(term, tile_rect, opts, theme, is_focused, buf)
            {
                hit.tiles.push(tile_hit);
            }
        }
    } else if let Some(term) = state.focused_buffer() {
        let tile_rect = viewport_rect.inset(8);
        if let Some(tile_hit) = render_terminal_tile(term, tile_rect, opts, theme, true, buf) {
            hit.tiles.push(tile_hit);
        }
    }

    hit
}

/// Compute tile `(cols, rows)` layout for any visible terminal count (1..=256+).
pub fn compute_tile_grid_for(count: usize) -> (i32, i32) {
    match count {
        0 | 1 => (1, 1),
        2 => (2, 1),
        3..=4 => (2, 2),
        5..=6 => (3, 2),
        7..=9 => (3, 3),
        10..=12 => (4, 3),
        13..=16 => (4, 4),
        n => {
            let cols = (n as f64).sqrt().ceil() as i32;
            let rows = (n as i32 + cols - 1) / cols;
            (cols.max(1), rows.max(1))
        }
    }
}

/// Render only tiled terminal grids directly into `buf` (no toolbar/inspector chrome) for
/// pure multi-grid rendering benchmarks and visual parity tests.
pub fn render_tiled_grids_only(
    terminals: &[&TerminalBuffer],
    focused: Option<TerminalRef>,
    opts: &RenderOptions,
    theme: &Theme,
    buf: &mut PixelBuffer,
) -> Vec<TileHit> {
    let full = buf.bounds();
    buf.clear(theme.canvas_bg);
    if terminals.is_empty() {
        return Vec::new();
    }
    let (grid_cols, grid_rows) = compute_tile_grid_for(terminals.len());
    let pad = if terminals.len() <= 16 { 6 } else { 2 };
    let inner = full.inset(pad);
    let tile_w = ((inner.w - pad * (grid_cols - 1)) / grid_cols).max(1);
    let tile_h = ((inner.h - pad * (grid_rows - 1)) / grid_rows).max(1);

    let mut hits = Vec::with_capacity(terminals.len());
    for (i, term) in terminals.iter().enumerate() {
        let tc = (i as i32) % grid_cols;
        let tr = (i as i32) / grid_cols;
        let tx = inner.x + tc * (tile_w + pad);
        let ty = inner.y + tr * (tile_h + pad);
        let tile_rect = Rect::new(tx, ty, tile_w, tile_h).intersect(full);
        let is_focused = Some(term.terminal_ref) == focused;
        if let Some(tile_hit) = render_terminal_tile(term, tile_rect, opts, theme, is_focused, buf)
        {
            hits.push(tile_hit);
        }
    }
    hits
}

fn render_terminal_tile(
    term: &TerminalBuffer,
    tile_rect: Rect,
    opts: &RenderOptions,
    theme: &Theme,
    is_focused: bool,
    buf: &mut PixelBuffer,
) -> Option<TileHit> {
    if tile_rect.w < 16 || tile_rect.h < TILE_HEADER_H + 8 {
        return None;
    }

    let grid = term.presented(opts.respect_sync_output);
    let border_col = if term.sync_pending && opts.respect_sync_output {
        theme.sync_badge
    } else if is_focused {
        theme.hud_border_active
    } else {
        theme.hud_border
    };

    buf.fill_rect_clipped(tile_rect, theme.default_bg, tile_rect);
    let header_rect = Rect::new(
        tile_rect.x + 1,
        tile_rect.y + 1,
        tile_rect.w - 2,
        TILE_HEADER_H,
    );
    buf.fill_rect_clipped(header_rect, theme.hud_bg, tile_rect);

    let screen_tag = match grid.screen {
        ScreenKind::Normal => "NORM",
        ScreenKind::Alternate => "ALT",
    };
    let sync_tag = if term.sync_pending && opts.respect_sync_output {
        format!(" SYNC:HOLD({})", term.sync_buffered_frames)
    } else if term.is_sync_mode_on() {
        " SYNC:ON".into()
    } else {
        String::new()
    };
    let title_part = if grid.title.is_empty() {
        String::new()
    } else {
        format!(" {}", grid.title)
    };
    let header_text = format!(
        "T{}#{} seq={} {}x{} {}{}{}",
        term.terminal_ref.terminal_id.0,
        term.terminal_ref.incarnation.0,
        grid.frame_seq,
        grid.cols,
        grid.rows,
        screen_tag,
        sync_tag,
        title_part
    );
    let text_col = if grid.screen == ScreenKind::Alternate {
        theme.alt_screen_badge
    } else if is_focused {
        theme.hud_fg
    } else {
        theme.hud_muted
    };
    draw_ui_text(
        buf,
        header_rect.x + 6,
        header_rect.y + 2,
        &header_text,
        text_col,
        header_rect,
    );

    let grid_clip = Rect::new(
        tile_rect.x + 2,
        header_rect.bottom() + 2,
        (tile_rect.w - 4).max(0),
        (tile_rect.h - TILE_HEADER_H - 4).max(0),
    )
    .intersect(tile_rect);

    let s = opts.scale.max(1) as i32;
    let cell_w = CELL_W * s;
    let cell_h = CELL_H * s;
    let left_gutter = 4 * s + 1;
    let origin_x = grid_clip.x + left_gutter;
    let origin_y = grid_clip.y + 1;

    render_terminal_grid(
        term, origin_x, origin_y, grid_clip, opts, theme, is_focused, buf,
    );
    let grid_outline = Rect::new(
        origin_x - 1,
        origin_y - 1,
        i32::from(grid.cols) * cell_w + 2,
        i32::from(grid.rows) * cell_h + 2,
    );
    buf.stroke_rect_clipped(grid_outline, theme.hud_border, grid_clip);
    buf.stroke_rect_clipped(tile_rect, border_col, tile_rect);

    Some(TileHit {
        terminal_ref: term.terminal_ref,
        tile_rect,
        grid_clip,
        origin_x,
        origin_y,
        cell_w,
        cell_h,
        cols: grid.cols,
        rows: grid.rows,
    })
}

pub(crate) trait HudTarget {
    fn fill_rect_clipped(&mut self, rect: Rect, color: Rgb, clip: Rect);
    fn stroke_rect_clipped(&mut self, rect: Rect, color: Rgb, clip: Rect);
    fn draw_hline_clipped(&mut self, x: i32, y: i32, len: i32, color: Rgb, clip: Rect);
    fn draw_vline_clipped(&mut self, x: i32, y: i32, len: i32, color: Rgb, clip: Rect);
    fn draw_ui_text(&mut self, x: i32, y: i32, text: &str, fg: Rgb, clip: Rect);
}

impl HudTarget for PixelBuffer {
    fn fill_rect_clipped(&mut self, rect: Rect, color: Rgb, clip: Rect) {
        PixelBuffer::fill_rect_clipped(self, rect, color, clip);
    }
    fn stroke_rect_clipped(&mut self, rect: Rect, color: Rgb, clip: Rect) {
        PixelBuffer::stroke_rect_clipped(self, rect, color, clip);
    }
    fn draw_hline_clipped(&mut self, x: i32, y: i32, len: i32, color: Rgb, clip: Rect) {
        PixelBuffer::draw_hline_clipped(self, x, y, len, color, clip);
    }
    fn draw_vline_clipped(&mut self, x: i32, y: i32, len: i32, color: Rgb, clip: Rect) {
        PixelBuffer::draw_vline_clipped(self, x, y, len, color, clip);
    }
    fn draw_ui_text(&mut self, x: i32, y: i32, text: &str, fg: Rgb, clip: Rect) {
        draw_ui_text(self, x, y, text, fg, clip);
    }
}

pub(crate) fn render_toolbar<T: HudTarget>(
    state: &ViewerState,
    opts: &RenderOptions,
    theme: &Theme,
    rect: Rect,
    buf: &mut T,
    hit: &mut LayoutHitMap,
) {
    buf.fill_rect_clipped(rect, theme.hud_bg, rect);
    buf.draw_hline_clipped(rect.x, rect.bottom() - 1, rect.w, theme.hud_border, rect);

    let (mode_label, mode_bg, source_label) = match &state.mode {
        ViewerMode::Replay { source } => ("REPLAY", Rgb::new(0x1D, 0x4E, 0xD8), source.as_str()),
        ViewerMode::Live {
            socket,
            connected: true,
            ..
        } => ("LIVE", Rgb::new(0x15, 0x80, 0x3D), socket.as_str()),
        ViewerMode::Live {
            socket,
            connected: false,
            ..
        } => ("DISC", Rgb::new(0xB9, 0x1C, 0x1C), socket.as_str()),
    };

    let badge_w = (mode_label.len() as i32) * CELL_W + 12;
    let badge_rect = Rect::new(rect.x + 6, rect.y + 4, badge_w, rect.h - 8);
    buf.fill_rect_clipped(badge_rect, mode_bg, rect);
    buf.draw_ui_text(
        badge_rect.x + 6,
        badge_rect.y + 3,
        mode_label,
        Rgb::new(0xFF, 0xFF, 0xFF),
        badge_rect,
    );

    let total = state.timeline.len();
    let frame_num = if total == 0 {
        0
    } else {
        state.cursor_index + 1
    };
    let ts_ms = state.current_entry().map(|e| e.timestamp_ms).unwrap_or(0);
    let term_count = state.terminal_count();
    let input_tag = if opts.input_mode { " [INPUT]" } else { "" };
    let page_tag = if opts.multi_view && term_count > MAX_TILES_PER_PAGE {
        let pages = term_count.div_ceil(MAX_TILES_PER_PAGE);
        format!(" P{}/{}", opts.tile_page.min(pages - 1) + 1, pages)
    } else {
        String::new()
    };

    let status_text = format!(
        "{} | F {}/{} +{}ms | {}T{}{}",
        truncate_left(source_label, 28),
        frame_num,
        total,
        ts_ms,
        term_count,
        page_tag,
        input_tag
    );

    // Right-aligned toolbar buttons
    let play_lbl = if opts.playing { "Pause" } else { "Play" };
    let view_lbl = if opts.multi_view { "Multi" } else { "1Term" };
    let button_specs: [(&str, bool, ToolbarAction); 8] = [
        (play_lbl, opts.playing, ToolbarAction::TogglePlay),
        ("<", false, ToolbarAction::StepBack),
        (">", false, ToolbarAction::StepForward),
        ("Dirty", opts.show_dirty_rows, ToolbarAction::ToggleDirty),
        (
            "Width",
            opts.show_width_overlay,
            ToolbarAction::ToggleWidths,
        ),
        (
            "Sync",
            opts.respect_sync_output,
            ToolbarAction::ToggleSyncGate,
        ),
        (view_lbl, opts.multi_view, ToolbarAction::ToggleMultiView),
        ("Insp", opts.show_inspector, ToolbarAction::ToggleInspector),
    ];

    let mut right_x = rect.right() - 6;
    for &(label, active, action) in button_specs.iter().rev() {
        let bw = (label.len() as i32) * CELL_W + 10;
        let bx = right_x - bw;
        if bx < badge_rect.right() + 80 {
            break;
        }
        let brect = Rect::new(bx, rect.y + 4, bw, rect.h - 8);
        let fill = if active {
            theme.hud_button_active
        } else {
            theme.hud_button_bg
        };
        buf.fill_rect_clipped(brect, fill, rect);
        buf.stroke_rect_clipped(brect, theme.hud_border, rect);
        buf.draw_ui_text(brect.x + 5, brect.y + 3, label, theme.hud_fg, brect);
        hit.buttons.push((brect, action));
        right_x = bx - 4;
    }

    let status_clip = Rect::new(
        badge_rect.right() + 8,
        rect.y,
        (right_x - (badge_rect.right() + 12)).max(0),
        rect.h,
    );
    buf.draw_ui_text(
        status_clip.x,
        rect.y + 7,
        &status_text,
        theme.hud_fg,
        status_clip,
    );
}

pub(crate) fn render_inspector_panel<T: HudTarget>(
    state: &ViewerState,
    opts: &RenderOptions,
    theme: &Theme,
    rect: Rect,
    buf: &mut T,
) {
    buf.fill_rect_clipped(rect, theme.hud_panel_bg, rect);
    buf.draw_vline_clipped(rect.x, rect.y, rect.h, theme.hud_border, rect);

    let x = rect.x + 10;
    let mut y = rect.y + 8;
    let line_h = 17;
    let text_clip = rect.inset(4);

    // Current timeline entry
    draw_section_header(buf, x, &mut y, "TIMELINE & STREAM", theme, text_clip);
    if let Some(entry) = state.current_entry() {
        draw_kv(
            buf,
            x,
            &mut y,
            line_h,
            &format!("Msg: #{} (+{}ms)", entry.index + 1, entry.timestamp_ms),
            theme.hud_fg,
            text_clip,
        );
        draw_kv(
            buf,
            x,
            &mut y,
            line_h,
            &format!(
                "Wire: {} frame(s){}",
                entry.wire_frames,
                if entry.was_fragmented { " [FRAG]" } else { "" }
            ),
            if entry.was_fragmented {
                theme.hud_accent
            } else {
                theme.hud_muted
            },
            text_clip,
        );
        draw_kv(
            buf,
            x,
            &mut y,
            line_h,
            &truncate_right(&entry.summary, 36),
            theme.hud_muted,
            text_clip,
        );
    }
    if let Some(ref notice) = state.status_notice {
        draw_kv(
            buf,
            x,
            &mut y,
            line_h,
            &truncate_right(notice, 36),
            theme.sync_badge,
            text_clip,
        );
    }

    let Some(term) = state.focused_buffer() else {
        return;
    };
    let live = &term.live;
    let shown = term.presented(opts.respect_sync_output);

    y += 4;
    draw_section_header(buf, x, &mut y, "TERMINAL & FRAME", theme, text_clip);
    draw_kv(
        buf,
        x,
        &mut y,
        line_h,
        &format!(
            "Ref: id={} inc={}",
            term.terminal_ref.terminal_id.0, term.terminal_ref.incarnation.0
        ),
        theme.hud_fg,
        text_clip,
    );
    let seq_line = match live.base_seq {
        Some(base) => format!("Seq: {} -> {} (UPDATE)", base, live.frame_seq),
        None => format!("Seq: {} (SNAPSHOT)", live.frame_seq),
    };
    draw_kv(buf, x, &mut y, line_h, &seq_line, theme.hud_fg, text_clip);
    draw_kv(
        buf,
        x,
        &mut y,
        line_h,
        &format!(
            "Grid: {}x{} {:?} sb={}",
            live.cols, live.rows, live.screen, live.scrollback_lines
        ),
        theme.hud_muted,
        text_clip,
    );
    let sync_line = if term.sync_pending && opts.respect_sync_output {
        format!(
            "Sync: HELD ({} buffered, show seq={})",
            term.sync_buffered_frames, shown.frame_seq
        )
    } else if term.is_sync_mode_on() {
        "Sync: DEC 2026 ON (bypassed)".into()
    } else {
        "Sync: OFF (committed)".into()
    };
    draw_kv(
        buf,
        x,
        &mut y,
        line_h,
        &sync_line,
        if term.is_sync_mode_on() {
            theme.sync_badge
        } else {
            theme.hud_muted
        },
        text_clip,
    );

    let dirty_str = if live.was_snapshot {
        format!("Dirty: ALL ({} rows)", live.rows)
    } else if live.dirty_rows.is_empty() {
        "Dirty: none".into()
    } else {
        let preview: Vec<String> = live
            .dirty_rows
            .iter()
            .take(8)
            .map(ToString::to_string)
            .collect();
        let suffix = if live.dirty_rows.len() > 8 {
            ",..."
        } else {
            ""
        };
        format!("Dirty: [{}{}]", preview.join(","), suffix)
    };
    draw_kv(
        buf,
        x,
        &mut y,
        line_h,
        &dirty_str,
        theme.dirty_gutter,
        text_clip,
    );

    y += 4;
    draw_section_header(buf, x, &mut y, "CURSOR & MODES", theme, text_clip);
    draw_kv(
        buf,
        x,
        &mut y,
        line_h,
        &format!(
            "Pos: ({},{}) {:?} vis={} blk={}",
            live.cursor.col,
            live.cursor.row,
            live.cursor.shape,
            bool_yn(live.cursor.visible),
            bool_yn(live.cursor.blinking)
        ),
        theme.hud_fg,
        text_clip,
    );
    let modes_str = format_modes(live.modes);
    draw_kv(
        buf,
        x,
        &mut y,
        line_h,
        &truncate_right(&format!("Modes: {modes_str}"), 36),
        theme.hud_muted,
        text_clip,
    );

    // Cell Inspector (defaults to cursor position when no cell is hovered/pinned)
    y += 4;
    draw_section_header(buf, x, &mut y, "CELL INSPECTOR", theme, text_clip);
    let (ic, ir) = opts
        .inspected_cell
        .unwrap_or((shown.cursor.col, shown.cursor.row));
    if let Some(cell) = shown.cell_at(ic, ir) {
        let row_wrapped = shown
            .rows_data
            .get(usize::from(ir))
            .is_some_and(|r| r.flags.is_wrapped());
        draw_kv(
            buf,
            x,
            &mut y,
            line_h,
            &format!(
                "Cell ({},{}) {:?}{}",
                ic,
                ir,
                cell.width,
                if row_wrapped { " WRAP" } else { "" }
            ),
            theme.inspect_outline,
            text_clip,
        );
        let content_desc = match &cell.content {
            CellContent::Empty => "Content: <empty>".into(),
            CellContent::Char(ch) => {
                format!("Char: '{}' U+{:04X}", sanitize_ascii(*ch), *ch as u32)
            }
            CellContent::Grapheme(g) => format!("Grapheme: {}B {}cp", g.len(), g.chars().count()),
        };
        draw_kv(
            buf,
            x,
            &mut y,
            line_h,
            &content_desc,
            theme.hud_fg,
            text_clip,
        );

        // FG & BG color rows with live color swatches
        let fg_rgb = resolve_color(cell.style.fg, theme.default_fg);
        let bg_rgb = resolve_color(cell.style.bg, theme.default_bg);
        draw_color_line(
            buf,
            x,
            &mut y,
            line_h,
            "FG",
            cell.style.fg,
            fg_rgb,
            theme,
            text_clip,
        );
        draw_color_line(
            buf,
            x,
            &mut y,
            line_h,
            "BG",
            cell.style.bg,
            bg_rgb,
            theme,
            text_clip,
        );
        if cell.style.underline_color != Color::Default {
            let ul_rgb = resolve_color(cell.style.underline_color, fg_rgb);
            draw_color_line(
                buf,
                x,
                &mut y,
                line_h,
                "UL",
                cell.style.underline_color,
                ul_rgb,
                theme,
                text_clip,
            );
        }
        draw_kv(
            buf,
            x,
            &mut y,
            line_h,
            &truncate_right(&format!("Attrs: {}", format_attrs(cell.style.attrs)), 36),
            theme.hud_muted,
            text_clip,
        );
        if cell.style.hyperlink_id != 0 {
            let uri = term
                .resolve_hyperlink(cell.style.hyperlink_id)
                .unwrap_or("<unresolved>");
            draw_kv(
                buf,
                x,
                &mut y,
                line_h,
                &truncate_right(&format!("Link#{}: {}", cell.style.hyperlink_id, uri), 36),
                theme.hyperlink_accent,
                text_clip,
            );
        }
    }

    // Recent Ordered Events
    if !term.events.is_empty() && y + 40 < rect.bottom() {
        y += 4;
        draw_section_header(
            buf,
            x,
            &mut y,
            &format!("EVENTS ({})", term.total_events_received),
            theme,
            text_clip,
        );
        for ev in term.events.iter().rev().take(4) {
            if y + line_h > rect.bottom() - 22 {
                break;
            }
            let desc = format_event(&ev.event);
            draw_kv(
                buf,
                x,
                &mut y,
                line_h,
                &truncate_right(&format!("#{} {}", ev.event_seq, desc), 36),
                theme.hud_muted,
                text_clip,
            );
        }
    }

    // Bottom shortcut hint
    if rect.h >= 60 {
        let hint_y = rect.bottom() - 20;
        buf.draw_hline_clipped(rect.x + 1, hint_y - 4, rect.w - 1, theme.hud_border, rect);
        buf.draw_ui_text(
            x,
            hint_y,
            "Spc:Play </>:Step D W S M Tab P:PNG",
            theme.hud_muted,
            text_clip,
        );
    }
}

fn draw_section_header<T: HudTarget>(
    buf: &mut T,
    x: i32,
    y: &mut i32,
    title: &str,
    theme: &Theme,
    clip: Rect,
) {
    buf.draw_ui_text(x, *y, title, theme.hud_accent, clip);
    *y += 16;
    buf.draw_hline_clipped(x, *y, clip.right() - x - 4, theme.hud_border, clip);
    *y += 4;
}

fn draw_kv<T: HudTarget>(
    buf: &mut T,
    x: i32,
    y: &mut i32,
    line_h: i32,
    text: &str,
    color: Rgb,
    clip: Rect,
) {
    if *y + 16 > clip.bottom() {
        return;
    }
    buf.draw_ui_text(x, *y, text, color, clip);
    *y += line_h;
}

#[allow(clippy::too_many_arguments)]
fn draw_color_line<T: HudTarget>(
    buf: &mut T,
    x: i32,
    y: &mut i32,
    line_h: i32,
    label: &str,
    raw: Color,
    resolved: Rgb,
    theme: &Theme,
    clip: Rect,
) {
    if *y + 16 > clip.bottom() {
        return;
    }
    let swatch = Rect::new(x, *y + 2, 12, 12);
    buf.fill_rect_clipped(swatch, resolved, clip);
    buf.stroke_rect_clipped(swatch, theme.hud_border, clip);
    let desc = match raw {
        Color::Default => format!(
            "{label}: Default (#{:02X}{:02X}{:02X})",
            resolved.r, resolved.g, resolved.b
        ),
        Color::Indexed(i) => format!(
            "{label}: Idx({i}) #{:02X}{:02X}{:02X}",
            resolved.r, resolved.g, resolved.b
        ),
        Color::Rgb(r, g, b) => format!("{label}: Rgb({r},{g},{b})"),
    };
    buf.draw_ui_text(x + 18, *y, &desc, theme.hud_fg, clip);
    *y += line_h;
}

fn bool_yn(v: bool) -> &'static str {
    if v {
        "Y"
    } else {
        "N"
    }
}

fn sanitize_ascii(ch: char) -> char {
    if ch.is_ascii_graphic() || ch == ' ' {
        ch
    } else {
        '.'
    }
}

fn truncate_right(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars && max_chars > 1 {
        out.pop();
        out.push('~');
    }
    out
}

fn truncate_left(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_owned()
    } else {
        let skip = count.saturating_sub(max_chars.saturating_sub(2));
        format!("..{}", s.chars().skip(skip).collect::<String>())
    }
}

fn format_modes(m: TerminalModes) -> String {
    let flags: [(u32, &str); 12] = [
        (TerminalModes::AUTO_WRAP, "WRAP"),
        (TerminalModes::ALT_SCREEN, "ALT"),
        (TerminalModes::SYNCHRONIZED_OUTPUT, "SYNC"),
        (TerminalModes::BRACKETED_PASTE, "PASTE"),
        (TerminalModes::APPLICATION_CURSOR_KEYS, "APPCUR"),
        (TerminalModes::FOCUS_REPORTING, "FOCUS"),
        (TerminalModes::MOUSE_X10, "MX10"),
        (TerminalModes::MOUSE_BUTTON_EVENT, "MBTN"),
        (TerminalModes::MOUSE_ANY_EVENT, "MANY"),
        (TerminalModes::MOUSE_SGR_EXT, "MSGR"),
        (TerminalModes::REVERSE_VIDEO, "REV"),
        (TerminalModes::KITTY_KEYBOARD_ACTIVE, "KITTY"),
    ];
    let active: Vec<&str> = flags
        .iter()
        .filter_map(|&(bit, name)| ((m.0 & bit) != 0).then_some(name))
        .collect();
    if active.is_empty() {
        "NONE".into()
    } else {
        active.join("|")
    }
}

fn format_attrs(a: CellAttrs) -> String {
    let flags: [(u16, &str); 13] = [
        (CellAttrs::BOLD, "BOLD"),
        (CellAttrs::FAINT, "FAINT"),
        (CellAttrs::ITALIC, "ITAL"),
        (CellAttrs::UNDERLINE_SINGLE, "UL1"),
        (CellAttrs::UNDERLINE_DOUBLE, "UL2"),
        (CellAttrs::UNDERLINE_CURLY, "UL~"),
        (CellAttrs::UNDERLINE_DOTTED, "UL."),
        (CellAttrs::UNDERLINE_DASHED, "UL-"),
        (CellAttrs::BLINK, "BLK"),
        (CellAttrs::INVERSE, "INV"),
        (CellAttrs::INVISIBLE, "HID"),
        (CellAttrs::STRIKETHROUGH, "STRK"),
        (CellAttrs::OVERLINE, "OVRL"),
    ];
    let active: Vec<&str> = flags
        .iter()
        .filter_map(|&(bit, name)| ((a.0 & bit) != 0).then_some(name))
        .collect();
    if active.is_empty() {
        "NONE".into()
    } else {
        active.join("|")
    }
}

fn format_event(ev: &TerminalEvent) -> String {
    match ev {
        TerminalEvent::Bell => "Bell".into(),
        TerminalEvent::ClipboardSet { target, data } => {
            format!("Clip({target:?}, {}B)", data.len())
        }
        TerminalEvent::Progress { state, percent } => {
            format!("Prog({state:?} {percent}%)")
        }
        TerminalEvent::HyperlinkDefine {
            hyperlink_id, uri, ..
        } => format!("Link#{hyperlink_id} {uri}"),
        TerminalEvent::FocusChanged { focused } => format!("Focus({focused})"),
        TerminalEvent::MouseModeChanged {
            tracking,
            sgr_encoding,
        } => format!("Mouse({tracking:?} sgr={sgr_encoding})"),
    }
}
