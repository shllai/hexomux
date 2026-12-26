use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use hexomux_proto::{
    CellAttrs, CellContent, CellWidth, CursorShape, CursorState, ScreenKind, TerminalModes,
    TerminalRef,
};

use crate::canvas::{PixelBuffer, Rect};
use crate::font::{glyph_8x16, CELL_H, CELL_W};
use crate::gpu::atlas::{AtlasKey, GlyphAtlas};
use crate::palette::{resolve_color, Rgb, Theme};
use crate::renderer::{
    compute_tile_grid_for, render_inspector_panel, render_toolbar, resolve_cell_colors, HudTarget,
    LayoutHitMap, RenderOptions, TileHit, INSPECTOR_W, TILE_HEADER_H, TOOLBAR_H,
};
use crate::state::{GridPresentation, TerminalBuffer, ViewerMode, ViewerState};

const INSTANCE_STRIDE: u64 = 52; // 4*f32 + 4*f32 + 4*f32 + u32
const INITIAL_INSTANCE_CAPACITY: usize = 16_384;
const TARGET_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// Configuration for creating a [`GpuRenderer`].
#[derive(Debug, Clone)]
pub struct GpuBackendConfig {
    pub width: u32,
    pub height: u32,
    pub atlas_width: u32,
    pub atlas_height: u32,
    pub allow_fallback_adapter: bool,
    pub dirty_batching: bool,
}

impl Default for GpuBackendConfig {
    fn default() -> Self {
        Self {
            width: 1180,
            height: 720,
            atlas_width: GlyphAtlas::DEFAULT_WIDTH,
            atlas_height: GlyphAtlas::DEFAULT_HEIGHT,
            allow_fallback_adapter: true,
            dirty_batching: true,
        }
    }
}

/// Active `wgpu` adapter metadata reported for benchmark transparency.
#[derive(Debug, Clone)]
pub struct GpuAdapterInfo {
    pub name: String,
    pub backend: String,
    pub device_type: String,
    pub driver: String,
    pub driver_info: String,
}

/// Explicit GPU memory allocation breakdown in bytes.
#[derive(Debug, Clone, Copy, Default)]
pub struct GpuMemoryUsage {
    pub atlas_texture_bytes: u64,
    pub target_texture_bytes: u64,
    pub instance_buffer_bytes: u64,
    pub uniform_buffer_bytes: u64,
    pub readback_buffer_bytes: u64,
    pub total_bytes: u64,
}

/// Per-frame GPU rendering telemetry returned by every render call.
#[derive(Debug, Clone, Copy, Default)]
pub struct GpuFrameStats {
    pub total_frame_us: u64,
    pub cpu_encode_us: u64,
    pub gpu_submit_wait_us: u64,
    pub dirty_rows_drawn: usize,
    pub total_visible_rows: usize,
    pub instances_drawn: usize,
    pub draw_calls: u32,
    pub atlas_glyph_count: usize,
    pub atlas_uploads: u64,
    pub atlas_hit_rate_pct: f64,
    pub atlas_occupancy_pct: f64,
    pub full_redraw: bool,
    pub memory: GpuMemoryUsage,
}

/// Pixel-by-pixel visual diff report comparing GPU output against `HV1` software reference.
#[derive(Debug, Clone, Copy, Default)]
pub struct VisualDiffReport {
    pub width: u32,
    pub height: u32,
    pub total_pixels: u64,
    pub differing_pixels: u64,
    pub max_channel_delta: u8,
    pub mean_abs_delta: f64,
    pub first_diff: Option<(u32, u32, Rgb, Rgb)>,
}

/// Compare two [`PixelBuffer`] framebuffers pixel-for-pixel across all RGB channels.
pub fn compare_pixel_buffers(reference: &PixelBuffer, candidate: &PixelBuffer) -> VisualDiffReport {
    assert_eq!(
        (reference.width(), reference.height()),
        (candidate.width(), candidate.height()),
        "compare_pixel_buffers dimension mismatch"
    );
    let w = reference.width();
    let h = reference.height();
    let total_pixels = u64::from(w) * u64::from(h);
    let mut differing_pixels = 0u64;
    let mut max_channel_delta = 0u8;
    let mut sum_delta = 0u64;
    let mut first_diff = None;

    let ref_px = reference.pixels();
    let cand_px = candidate.pixels();
    for (idx, (&rp, &cp)) in ref_px.iter().zip(cand_px.iter()).enumerate() {
        if rp != cp {
            differing_pixels += 1;
            let rc = Rgb::from_u32(rp);
            let cc = Rgb::from_u32(cp);
            let dr = rc.r.abs_diff(cc.r);
            let dg = rc.g.abs_diff(cc.g);
            let db = rc.b.abs_diff(cc.b);
            let m = dr.max(dg).max(db);
            max_channel_delta = max_channel_delta.max(m);
            sum_delta += u64::from(dr) + u64::from(dg) + u64::from(db);
            if first_diff.is_none() {
                let x = (idx as u32) % w;
                let y = (idx as u32) / w;
                first_diff = Some((x, y, rc, cc));
            }
        }
    }

    let mean_abs_delta = if total_pixels == 0 {
        0.0
    } else {
        sum_delta as f64 / (total_pixels as f64 * 3.0)
    };

    VisualDiffReport {
        width: w,
        height: h,
        total_pixels,
        differing_pixels,
        max_channel_delta,
        mean_abs_delta,
        first_diff,
    }
}

/// CPU-side instanced quad batcher feeding the single batched `wgpu` draw pass.
struct GpuBatcher<'a> {
    bounds: Rect,
    atlas: &'a mut GlyphAtlas,
    bytes: &'a mut Vec<u8>,
    instance_count: usize,
    atlas_overflow: bool,
}

impl<'a> GpuBatcher<'a> {
    fn new(bounds: Rect, atlas: &'a mut GlyphAtlas, bytes: &'a mut Vec<u8>) -> Self {
        bytes.clear();
        Self {
            bounds,
            atlas,
            bytes,
            instance_count: 0,
            atlas_overflow: false,
        }
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn push_raw(
        &mut self,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        u0: f32,
        v0: f32,
        u1: f32,
        v1: f32,
        color: Rgb,
        alpha: u8,
        mode: u32,
    ) {
        self.bytes.extend_from_slice(&x0.to_le_bytes());
        self.bytes.extend_from_slice(&y0.to_le_bytes());
        self.bytes.extend_from_slice(&x1.to_le_bytes());
        self.bytes.extend_from_slice(&y1.to_le_bytes());
        self.bytes.extend_from_slice(&u0.to_le_bytes());
        self.bytes.extend_from_slice(&v0.to_le_bytes());
        self.bytes.extend_from_slice(&u1.to_le_bytes());
        self.bytes.extend_from_slice(&v1.to_le_bytes());
        self.bytes
            .extend_from_slice(&(f32::from(color.r) / 255.0).to_le_bytes());
        self.bytes
            .extend_from_slice(&(f32::from(color.g) / 255.0).to_le_bytes());
        self.bytes
            .extend_from_slice(&(f32::from(color.b) / 255.0).to_le_bytes());
        self.bytes
            .extend_from_slice(&(f32::from(alpha) / 255.0).to_le_bytes());
        self.bytes.extend_from_slice(&mode.to_le_bytes());
        self.instance_count += 1;
    }

    #[inline]
    fn fill_rect_alpha(&mut self, rect: Rect, color: Rgb, alpha: u8, clip: Rect) {
        let eff = rect.intersect(clip).intersect(self.bounds);
        if eff.is_empty() {
            return;
        }
        self.push_raw(
            eff.x as f32,
            eff.y as f32,
            eff.right() as f32,
            eff.bottom() as f32,
            0.0,
            0.0,
            0.0,
            0.0,
            color,
            alpha,
            0,
        );
    }

    #[inline]
    fn fill_rect(&mut self, rect: Rect, color: Rgb, clip: Rect) {
        self.fill_rect_alpha(rect, color, 255, clip);
    }

    #[inline]
    fn stroke_rect(&mut self, rect: Rect, color: Rgb, clip: Rect) {
        if rect.is_empty() {
            return;
        }
        self.fill_rect(Rect::new(rect.x, rect.y, rect.w, 1), color, clip);
        self.fill_rect(Rect::new(rect.x, rect.bottom() - 1, rect.w, 1), color, clip);
        self.fill_rect(Rect::new(rect.x, rect.y, 1, rect.h), color, clip);
        self.fill_rect(Rect::new(rect.right() - 1, rect.y, 1, rect.h), color, clip);
    }

    #[inline]
    fn set_pixel(&mut self, x: i32, y: i32, color: Rgb, clip: Rect) {
        self.fill_rect(Rect::new(x, y, 1, 1), color, clip);
    }

    fn draw_atlas_glyph(&mut self, x: i32, y: i32, key: &AtlasKey, fg: Rgb, clip: Rect) {
        let Some(region) = self.atlas.get_or_insert(key) else {
            self.atlas_overflow = true;
            return;
        };
        let glyph_rect = Rect::new(x, y, region.w as i32, region.h as i32);
        let eff = glyph_rect.intersect(clip).intersect(self.bounds);
        if eff.is_empty() {
            return;
        }
        let aw = self.atlas.width() as f32;
        let ah = self.atlas.height() as f32;
        let u0 = (region.x as f32 + (eff.x - x) as f32) / aw;
        let v0 = (region.y as f32 + (eff.y - y) as f32) / ah;
        let u1 = (region.x as f32 + (eff.right() - x) as f32) / aw;
        let v1 = (region.y as f32 + (eff.bottom() - y) as f32) / ah;

        self.push_raw(
            eff.x as f32,
            eff.y as f32,
            eff.right() as f32,
            eff.bottom() as f32,
            u0,
            v0,
            u1,
            v1,
            fg,
            255,
            region.mode,
        );
    }

    fn draw_ui_text_clipped(&mut self, x: i32, y: i32, text: &str, fg: Rgb, clip: Rect) {
        let mut cx = x;
        for ch in text.chars() {
            if cx >= clip.right() {
                break;
            }
            if ch != ' ' {
                let mapped = if glyph_8x16(ch).is_some() { ch } else { '?' };
                let key = AtlasKey::MonoChar {
                    ch: mapped,
                    scale: 1,
                    bold: false,
                    italic: false,
                };
                self.draw_atlas_glyph(cx, y, &key, fg, clip);
            }
            cx += CELL_W;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_cell_glyph(
        &mut self,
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
        let s = scale.clamp(1, 3) as u8;
        match content {
            CellContent::Empty => {}
            CellContent::Char(ch) => {
                if is_wide {
                    let key = AtlasKey::WideChar {
                        ch: *ch,
                        fg: (fg.r, fg.g, fg.b),
                        bg: (bg.r, bg.g, bg.b),
                        scale: s,
                        bold,
                    };
                    self.draw_atlas_glyph(x, y, &key, fg, clip);
                } else if *ch == ' ' {
                    // Blank space emits 0 foreground pixels.
                } else if glyph_8x16(*ch).is_some() {
                    let key = AtlasKey::MonoChar {
                        ch: *ch,
                        scale: s,
                        bold,
                        italic,
                    };
                    self.draw_atlas_glyph(x, y, &key, fg, clip);
                } else {
                    let key = AtlasKey::UnknownNarrow { scale: s };
                    self.draw_atlas_glyph(x, y, &key, fg, clip);
                }
            }
            CellContent::Grapheme(g) => {
                if is_wide {
                    let key = AtlasKey::WideGrapheme {
                        text: g.clone(),
                        fg: (fg.r, fg.g, fg.b),
                        bg: (bg.r, bg.g, bg.b),
                        scale: s,
                        bold,
                        italic,
                    };
                    self.draw_atlas_glyph(x, y, &key, fg, clip);
                } else {
                    let key = AtlasKey::NarrowGrapheme {
                        text: g.clone(),
                        scale: s,
                        bold,
                        italic,
                    };
                    self.draw_atlas_glyph(x, y, &key, fg, clip);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_underlines(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        s: i32,
        attrs: u16,
        color: Rgb,
        clip: Rect,
    ) -> bool {
        if (attrs & CellAttrs::UNDERLINE_CURLY) != 0 {
            for dx in 0..(w / s) {
                let phase = match dx % 4 {
                    0 => 14,
                    1 => 13,
                    2 => 14,
                    _ => 15,
                };
                self.fill_rect(Rect::new(x + dx * s, y + phase * s, s, s), color, clip);
            }
            true
        } else if (attrs & CellAttrs::UNDERLINE_DOUBLE) != 0 {
            self.fill_rect(Rect::new(x, y + 13 * s, w, s), color, clip);
            self.fill_rect(Rect::new(x, y + 15 * s, w, s), color, clip);
            true
        } else if (attrs & CellAttrs::UNDERLINE_DOTTED) != 0 {
            self.draw_dotted_line(x, y + 14 * s, w, s, color, clip);
            true
        } else if (attrs & CellAttrs::UNDERLINE_DASHED) != 0 {
            let mut dx = 0;
            while dx < w {
                let dash = (3 * s).min(w - dx);
                self.fill_rect(Rect::new(x + dx, y + 14 * s, dash, s), color, clip);
                dx += 5 * s;
            }
            true
        } else if (attrs & CellAttrs::UNDERLINE_SINGLE) != 0 {
            self.fill_rect(Rect::new(x, y + 14 * s, w, s), color, clip);
            true
        } else {
            false
        }
    }

    fn draw_dotted_line(&mut self, x: i32, y: i32, w: i32, s: i32, color: Rgb, clip: Rect) {
        let mut dx = 0;
        while dx < w {
            self.fill_rect(Rect::new(x + dx, y, s, s), color, clip);
            dx += 2 * s;
        }
    }

    /// Emit quads for one row `r_idx` of `grid` (background, glyphs, decorations, overlays,
    /// cursor if on this row, and inspected cell outline if on this row).
    #[allow(clippy::too_many_arguments)]
    fn draw_grid_row(
        &mut self,
        grid: &GridPresentation,
        r_idx: usize,
        origin_x: i32,
        origin_y: i32,
        clip: Rect,
        eff_clip: Rect,
        opts: &RenderOptions,
        theme: &Theme,
        base_fg: Rgb,
        base_bg: Rgb,
        is_focused: bool,
        clear_row_first: bool,
    ) {
        let Some(row) = grid.rows_data.get(r_idx) else {
            return;
        };
        let s = opts.scale.max(1) as i32;
        let cell_w = CELL_W * s;
        let cell_h = CELL_H * s;
        let ry = origin_y + (r_idx as i32) * cell_h;
        if ry >= eff_clip.bottom() || ry + cell_h <= eff_clip.y {
            return;
        }

        let row_rect = Rect::new(origin_x, ry, i32::from(grid.cols) * cell_w, cell_h);
        if clear_row_first {
            // Erase previous retained pixels on this dirty row and its left dirty-gutter margin.
            self.fill_rect(row_rect, base_bg, eff_clip);
            let gutter_w = (3 * s).min(cell_w);
            let margin_x = origin_x - gutter_w - s;
            if margin_x >= clip.x {
                self.fill_rect(
                    Rect::new(margin_x, ry, gutter_w, cell_h),
                    theme.default_bg,
                    clip,
                );
            }
        }

        // Pass 1: cell backgrounds.
        for (c_idx, cell) in row.cells.iter().enumerate() {
            let cx = origin_x + (c_idx as i32) * cell_w;
            if cx >= eff_clip.right() || cx + cell_w <= eff_clip.x {
                continue;
            }
            let (_fg, bg) = resolve_cell_colors(
                cell.style.fg,
                cell.style.bg,
                cell.style.attrs,
                base_fg,
                base_bg,
            );
            if bg != base_bg {
                self.fill_rect(Rect::new(cx, ry, cell_w, cell_h), bg, eff_clip);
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
                        self.fill_rect(
                            Rect::new(cx + cell_w - 2 * s, ry + cell_h - 2 * s, 2 * s, 2 * s),
                            theme.spacer_tail_overlay,
                            span_clip,
                        );
                    }
                    continue;
                }
                CellWidth::SpacerHead => {
                    if opts.show_width_overlay {
                        self.fill_rect_alpha(
                            Rect::new(cx, ry, cell_w, cell_h),
                            theme.spacer_head_overlay,
                            56,
                            span_clip,
                        );
                        self.stroke_rect(
                            Rect::new(cx, ry, cell_w, cell_h),
                            theme.spacer_head_overlay,
                            span_clip,
                        );
                        for d in 0..cell_w.min(cell_h) {
                            self.set_pixel(cx + d, ry + d, theme.spacer_head_overlay, span_clip);
                        }
                    }
                    continue;
                }
                CellWidth::Normal | CellWidth::Wide => {}
            }

            if !invisible {
                self.draw_cell_glyph(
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

                let ul_color = resolve_color(cell.style.underline_color, fg);
                let has_explicit_ul =
                    self.draw_underlines(cx, ry, span_w, s, attrs, ul_color, span_clip);

                if (attrs & CellAttrs::STRIKETHROUGH) != 0 {
                    self.fill_rect(
                        Rect::new(cx, ry + (CELL_H / 2) * s, span_w, s),
                        fg,
                        span_clip,
                    );
                }
                if (attrs & CellAttrs::OVERLINE) != 0 {
                    self.fill_rect(Rect::new(cx, ry, span_w, s), fg, span_clip);
                }
                if !has_explicit_ul && cell.style.hyperlink_id != 0 {
                    self.draw_dotted_line(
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
                    self.fill_rect(Rect::new(cx, ry, span_w, s), theme.wide_overlay, span_clip);
                    self.fill_rect(
                        Rect::new(cx, ry + cell_h - s, span_w, s),
                        theme.wide_overlay,
                        span_clip,
                    );
                }
                if matches!(cell.content, CellContent::Grapheme(_)) {
                    self.fill_rect(
                        Rect::new(cx + span_w - 3 * s, ry + s, 2 * s, 2 * s),
                        theme.grapheme_overlay,
                        span_clip,
                    );
                }
            }
        }

        // Dirty-row highlight overlay
        let r = r_idx as u16;
        if opts.show_dirty_rows && grid.is_dirty_row(r) {
            self.fill_rect_alpha(row_rect, theme.dirty_tint, 34, eff_clip);
            let gutter_w = (3 * s).min(cell_w);
            let margin_x = origin_x - gutter_w - s;
            if margin_x >= clip.x {
                self.fill_rect(
                    Rect::new(margin_x, ry, gutter_w, cell_h),
                    theme.dirty_gutter,
                    clip,
                );
            } else {
                self.fill_rect(
                    Rect::new(origin_x, ry, gutter_w, cell_h),
                    theme.dirty_gutter,
                    eff_clip,
                );
            }
        }

        // Soft-wrap indicator
        if opts.show_width_overlay && row.flags.is_wrapped() {
            let right_x = origin_x + i32::from(grid.cols) * cell_w - (3 * s).min(cell_w);
            self.fill_rect(
                Rect::new(right_x, ry, (3 * s).min(cell_w), cell_h),
                theme.wrap_overlay,
                eff_clip,
            );
        }

        // Cursor if located on this row
        if opts.show_cursor
            && grid.cursor.visible
            && (!grid.cursor.blinking || opts.cursor_blink_on)
            && grid.cursor.row == r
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
            let cw = cur_cols * cell_w;
            let cur_rect = Rect::new(cx, ry, cw, cell_h);
            let cur_clip = cur_rect.intersect(eff_clip);

            match grid.cursor.shape {
                CursorShape::Block => {
                    self.fill_rect(cur_rect, theme.cursor_bg, cur_clip);
                    if let Some(cell) = cur_cell {
                        let attrs = cell.style.attrs.0;
                        if (attrs & CellAttrs::INVISIBLE) == 0
                            && matches!(cell.width, CellWidth::Normal | CellWidth::Wide)
                        {
                            self.draw_cell_glyph(
                                cx,
                                ry,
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
                    self.fill_rect(
                        Rect::new(cx, ry + cell_h - h, cw, h),
                        theme.cursor_bg,
                        cur_clip,
                    );
                }
                CursorShape::Bar => {
                    let w = (2 * s).min(cell_w);
                    self.fill_rect(Rect::new(cx, ry, w, cell_h), theme.cursor_bg, cur_clip);
                }
                CursorShape::HollowBlock => {
                    for t in 0..s {
                        self.stroke_rect(cur_rect.inset(t), theme.cursor_bg, cur_clip);
                    }
                }
            }
        }

        // Inspected cell highlight outline if on this row
        if is_focused {
            if let Some((ic, ir)) = opts.inspected_cell {
                if ir == r && ic < grid.cols && ir < grid.rows {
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
                        ry,
                        span_cols * cell_w,
                        cell_h,
                    );
                    self.stroke_rect(rect, theme.inspect_outline, eff_clip);
                }
            }
        }
    }
}

impl HudTarget for GpuBatcher<'_> {
    fn fill_rect_clipped(&mut self, rect: Rect, color: Rgb, clip: Rect) {
        self.fill_rect(rect, color, clip);
    }

    fn stroke_rect_clipped(&mut self, rect: Rect, color: Rgb, clip: Rect) {
        self.stroke_rect(rect, color, clip);
    }

    fn draw_hline_clipped(&mut self, x: i32, y: i32, len: i32, color: Rgb, clip: Rect) {
        self.fill_rect(Rect::new(x, y, len, 1), color, clip);
    }

    fn draw_vline_clipped(&mut self, x: i32, y: i32, len: i32, color: Rgb, clip: Rect) {
        self.fill_rect(Rect::new(x, y, 1, len), color, clip);
    }

    fn draw_ui_text(&mut self, x: i32, y: i32, text: &str, fg: Rgb, clip: Rect) {
        self.draw_ui_text_clipped(x, y, text, fg, clip);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LayoutSignature {
    width: u32,
    height: u32,
    mode_kind: u8, // 0 = single grid, 1 = viewer frame, 2 = tiled grids only
    tile_count: usize,
    scale: u32,
    show_dirty_rows: bool,
    show_width_overlay: bool,
    show_cursor: bool,
    cursor_blink_on: bool,
    respect_sync_output: bool,
    show_inspector: bool,
    multi_view: bool,
    tile_page: usize,
}

#[derive(Debug, Clone)]
struct TileCacheEntry {
    terminal_ref: TerminalRef,
    tile_rect: Rect,
    cols: u16,
    rows: u16,
    screen: ScreenKind,
    reverse_video: bool,
    frame_seq: u64,
    cursor: CursorState,
    title: String,
    sync_pending: bool,
    sync_buffered_frames: u32,
    is_focused: bool,
    inspected_cell: Option<(u16, u16)>,
    prev_dirty_rows: Vec<u16>,
}

struct GpuContext {
    _instance: wgpu::Instance,
    device: wgpu::Device,
    queue: wgpu::Queue,
    quad_pipeline: wgpu::RenderPipeline,
    quad_bind_group: wgpu::BindGroup,
    viewport_uniform_buf: wgpu::Buffer,
    atlas_texture: wgpu::Texture,
    target_texture: wgpu::Texture,
    target_view: wgpu::TextureView,
    instance_buffer: wgpu::Buffer,
    instance_capacity: usize,
    readback_buffer: wgpu::Buffer,
    readback_padded_row: u32,
    blit_shader: wgpu::ShaderModule,
    blit_bind_group_layout: wgpu::BindGroupLayout,
    blit_bind_group: wgpu::BindGroup,
    blit_uniform_buf: wgpu::Buffer,
    blit_pipeline: Option<(wgpu::TextureFormat, wgpu::RenderPipeline)>,
    uncaptured_error_flag: Arc<AtomicBool>,
}

/// Optional `wgpu` GPU rendering backend with a shared glyph atlas, retained compositing target,
/// dirty-row batching, and explicit GPU context-loss / recovery support.
pub struct GpuRenderer {
    config: GpuBackendConfig,
    width: u32,
    height: u32,
    adapter_info: GpuAdapterInfo,
    ctx: Option<GpuContext>,
    simulated_loss: bool,
    atlas: GlyphAtlas,
    instance_scratch: Vec<u8>,
    last_layout: Option<LayoutSignature>,
    tile_cache: Vec<TileCacheEntry>,
    needs_full_redraw: bool,
    dirty_batching: bool,
    last_stats: GpuFrameStats,
}

impl GpuRenderer {
    /// Initialize a headless-capable `wgpu` GPU renderer (also usable for `winit` desktop surfaces).
    pub fn new(config: GpuBackendConfig) -> Result<Self, String> {
        let w = config.width.max(1);
        let h = config.height.max(1);
        let (ctx, adapter_info) = create_gpu_context(
            w,
            h,
            config.atlas_width,
            config.atlas_height,
            config.allow_fallback_adapter,
            None,
        )?;
        let atlas = GlyphAtlas::new(config.atlas_width, config.atlas_height);
        let dirty_batching = config.dirty_batching;
        Ok(Self {
            config,
            width: w,
            height: h,
            adapter_info,
            ctx: Some(ctx),
            simulated_loss: false,
            atlas,
            instance_scratch: Vec::with_capacity(INITIAL_INSTANCE_CAPACITY * INSTANCE_STRIDE as usize),
            last_layout: None,
            tile_cache: Vec::new(),
            needs_full_redraw: true,
            dirty_batching,
            last_stats: GpuFrameStats::default(),
        })
    }

    /// Create a `wgpu` instance + surface compatible with a `winit` window, and initialize
    /// [`GpuRenderer`] using an adapter compatible with that surface.
    pub fn new_for_window(
        config: GpuBackendConfig,
        window: Arc<winit::window::Window>,
    ) -> Result<(Self, wgpu::Surface<'static>, wgpu::SurfaceConfiguration), String> {
        let w = config.width.max(1);
        let h = config.height.max(1);
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::all(),
            ..Default::default()
        });
        let surface = instance
            .create_surface(window)
            .map_err(|e| format!("wgpu create_surface: {e}"))?;

        let (ctx, adapter_info, surf_cfg) = create_gpu_context_with_surface(
            instance,
            &surface,
            w,
            h,
            config.atlas_width,
            config.atlas_height,
            config.allow_fallback_adapter,
        )?;
        surface.configure(&ctx.device, &surf_cfg);

        let atlas = GlyphAtlas::new(config.atlas_width, config.atlas_height);
        let dirty_batching = config.dirty_batching;
        let renderer = Self {
            config,
            width: w,
            height: h,
            adapter_info,
            ctx: Some(ctx),
            simulated_loss: false,
            atlas,
            instance_scratch: Vec::with_capacity(INITIAL_INSTANCE_CAPACITY * INSTANCE_STRIDE as usize),
            last_layout: None,
            tile_cache: Vec::new(),
            needs_full_redraw: true,
            dirty_batching,
            last_stats: GpuFrameStats::default(),
        };
        Ok((renderer, surface, surf_cfg))
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn adapter_info(&self) -> &GpuAdapterInfo {
        &self.adapter_info
    }

    pub fn last_stats(&self) -> GpuFrameStats {
        self.last_stats
    }

    pub fn dirty_batching(&self) -> bool {
        self.dirty_batching
    }

    pub fn set_dirty_batching(&mut self, enabled: bool) {
        if self.dirty_batching != enabled {
            self.dirty_batching = enabled;
            self.invalidate();
        }
    }

    pub fn invalidate(&mut self) {
        self.needs_full_redraw = true;
        self.last_layout = None;
        self.tile_cache.clear();
    }

    pub fn atlas_glyph_count(&self) -> usize {
        self.atlas.glyph_count()
    }

    pub fn atlas_hit_rate_pct(&self) -> f64 {
        self.atlas.hit_rate_pct()
    }

    pub fn memory_usage(&self) -> GpuMemoryUsage {
        let Some(ref ctx) = self.ctx else {
            return GpuMemoryUsage::default();
        };
        let atlas_texture_bytes = self.atlas.texture_bytes();
        let target_texture_bytes = u64::from(self.width) * u64::from(self.height) * 4;
        let instance_buffer_bytes = (ctx.instance_capacity as u64) * INSTANCE_STRIDE;
        let uniform_buffer_bytes = 32; // viewport (16) + blit (16)
        let readback_buffer_bytes = u64::from(ctx.readback_padded_row) * u64::from(self.height);
        let total_bytes = atlas_texture_bytes
            + target_texture_bytes
            + instance_buffer_bytes
            + uniform_buffer_bytes
            + readback_buffer_bytes;
        GpuMemoryUsage {
            atlas_texture_bytes,
            target_texture_bytes,
            instance_buffer_bytes,
            uniform_buffer_bytes,
            readback_buffer_bytes,
            total_bytes,
        }
    }

    /// Returns `true` if a GPU context loss occurred (either via real `wgpu` device error or
    /// simulated via [`Self::simulate_context_loss`]).
    pub fn is_context_lost(&self) -> bool {
        if self.simulated_loss || self.ctx.is_none() {
            return true;
        }
        self.ctx
            .as_ref()
            .is_some_and(|c| c.uncaptured_error_flag.load(Ordering::Acquire))
    }

    /// Simulate a GPU device/context loss (`VK_ERROR_DEVICE_LOST` / driver reset), dropping all
    /// live `wgpu` resources so recovery can be tested deterministically.
    pub fn simulate_context_loss(&mut self) {
        self.ctx = None;
        self.simulated_loss = true;
        self.invalidate();
    }

    /// Recover from GPU context loss by re-creating the `wgpu` device, queue, pipelines, shared
    /// glyph atlas texture, and retained compositing target. Returns the measured recovery time.
    pub fn recover(&mut self) -> Result<Duration, String> {
        let t0 = Instant::now();
        self.ctx = None;
        self.atlas.clear_for_recovery();
        self.invalidate();

        let (ctx, info) = create_gpu_context(
            self.width,
            self.height,
            self.config.atlas_width,
            self.config.atlas_height,
            self.config.allow_fallback_adapter,
            None,
        )?;
        self.adapter_info = info;
        self.ctx = Some(ctx);
        self.simulated_loss = false;
        Ok(t0.elapsed())
    }

    /// Resize the retained GPU compositing target and staging readback buffer.
    pub fn resize(&mut self, width: u32, height: u32) {
        let w = width.max(1);
        let h = height.max(1);
        if self.width == w && self.height == h {
            return;
        }
        self.width = w;
        self.height = h;
        self.invalidate();

        if let Some(ref mut ctx) = self.ctx {
            let (target_texture, target_view) = create_target_texture(&ctx.device, w, h);
            let (readback_buffer, readback_padded_row) =
                create_readback_buffer(&ctx.device, w, h);
            let blit_bind_group = create_blit_bind_group(
                &ctx.device,
                &ctx.blit_bind_group_layout,
                &target_view,
                &ctx.blit_uniform_buf,
            );
            write_viewport_uniform(&ctx.queue, &ctx.viewport_uniform_buf, w, h);
            ctx.target_texture = target_texture;
            ctx.target_view = target_view;
            ctx.readback_buffer = readback_buffer;
            ctx.readback_padded_row = readback_padded_row;
            ctx.blit_bind_group = blit_bind_group;
        }
    }

    /// Configure a desktop window surface with the active `wgpu::Device`.
    pub fn configure_surface(
        &self,
        surface: &wgpu::Surface<'_>,
        surf_cfg: &wgpu::SurfaceConfiguration,
    ) -> Result<(), String> {
        let ctx = self
            .ctx
            .as_ref()
            .ok_or_else(|| "GPU context lost; call recover() first".to_string())?;
        surface.configure(&ctx.device, surf_cfg);
        Ok(())
    }

    /// Blit the retained `Rgba8Unorm` compositing target onto a desktop `wgpu::Surface` texture.
    pub fn present_to_surface(
        &mut self,
        surface: &wgpu::Surface<'_>,
        surface_format: wgpu::TextureFormat,
    ) -> Result<(), wgpu::SurfaceError> {
        let Some(ref mut ctx) = self.ctx else {
            return Err(wgpu::SurfaceError::Lost);
        };
        let frame = surface.get_current_texture()?;
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());

        let need_pipeline = match &ctx.blit_pipeline {
            Some((fmt, _)) => *fmt != surface_format,
            None => true,
        };
        if need_pipeline {
            let pipeline = create_blit_pipeline(
                &ctx.device,
                &ctx.blit_shader,
                &ctx.blit_bind_group_layout,
                surface_format,
            );
            ctx.blit_pipeline = Some((surface_format, pipeline));
        }

        let is_srgb: u32 = u32::from(surface_format.is_srgb());
        let mut blit_bytes = [0u8; 16];
        blit_bytes[0..4].copy_from_slice(&is_srgb.to_le_bytes());
        ctx.queue.write_buffer(&ctx.blit_uniform_buf, 0, &blit_bytes);

        let mut encoder = ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("hexomux-blit-encoder"),
            });
        {
            let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("hexomux-surface-blit"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            if let Some((_, ref pipeline)) = ctx.blit_pipeline {
                rpass.set_pipeline(pipeline);
                rpass.set_bind_group(0, &ctx.blit_bind_group, &[]);
                rpass.draw(0..3, 0..1);
            }
        }
        ctx.queue.submit(std::iter::once(encoder.finish()));
        frame.present();
        Ok(())
    }

    /// Render a single [`GridPresentation`] at `(origin_x, origin_y)` strictly clipped to `clip`,
    /// clearing the framebuffer to `clear_color` first (for direct parity tests with `HV1`).
    #[allow(clippy::too_many_arguments)]
    pub fn render_grid_presentation(
        &mut self,
        grid: &GridPresentation,
        origin_x: i32,
        origin_y: i32,
        clip: Rect,
        opts: &RenderOptions,
        theme: &Theme,
        is_focused: bool,
        clear_color: Rgb,
    ) -> Result<GpuFrameStats, String> {
        if self.is_context_lost() {
            return Err("GPU context lost".into());
        }
        let t_start = Instant::now();
        self.atlas.begin_frame();
        self.invalidate();

        let bounds = Rect::new(0, 0, self.width as i32, self.height as i32);
        let s = opts.scale.max(1) as i32;
        let cell_w = CELL_W * s;
        let cell_h = CELL_H * s;
        let grid_rect = Rect::new(
            origin_x,
            origin_y,
            i32::from(grid.cols) * cell_w,
            i32::from(grid.rows) * cell_h,
        );
        let eff_clip = grid_rect.intersect(clip).intersect(bounds);
        let reverse_video = (grid.modes.0 & TerminalModes::REVERSE_VIDEO) != 0;
        let (base_fg, base_bg) = if reverse_video {
            (theme.default_bg, theme.default_fg)
        } else {
            (theme.default_fg, theme.default_bg)
        };

        let mut instances_drawn;
        let mut dirty_rows_drawn;
        for attempt in 0..2 {
            let mut batch = GpuBatcher::new(bounds, &mut self.atlas, &mut self.instance_scratch);
            dirty_rows_drawn = 0;
            if !eff_clip.is_empty() {
                batch.fill_rect(eff_clip, base_bg, eff_clip);
                for r_idx in 0..grid.rows_data.len() {
                    batch.draw_grid_row(
                        grid,
                        r_idx,
                        origin_x,
                        origin_y,
                        clip,
                        eff_clip,
                        opts,
                        theme,
                        base_fg,
                        base_bg,
                        is_focused,
                        false,
                    );
                    dirty_rows_drawn += 1;
                }
            }
            instances_drawn = batch.instance_count;
            let overflow = batch.atlas_overflow;
            if overflow && attempt == 0 {
                self.atlas.clear_for_recovery();
                continue;
            }
            let cpu_encode_us = t_start.elapsed().as_micros() as u64;
            let gpu_submit_wait_us =
                self.submit_batch(true, clear_color, instances_drawn)?;
            let total_frame_us = t_start.elapsed().as_micros() as u64;
            let stats = GpuFrameStats {
                total_frame_us,
                cpu_encode_us,
                gpu_submit_wait_us,
                dirty_rows_drawn,
                total_visible_rows: grid.rows_data.len(),
                instances_drawn,
                draw_calls: u32::from(instances_drawn > 0),
                atlas_glyph_count: self.atlas.glyph_count(),
                atlas_uploads: self.atlas.uploads_this_frame,
                atlas_hit_rate_pct: self.atlas.hit_rate_pct(),
                atlas_occupancy_pct: self.atlas.occupancy_pct(),
                full_redraw: true,
                memory: self.memory_usage(),
            };
            self.last_stats = stats;
            return Ok(stats);
        }
        Err("glyph atlas exhausted even after reset".into())
    }

    /// Render the full standalone viewer frame (toolbar + optional inspector + 1..N tiled
    /// terminals) using the shared glyph atlas and dirty-row batching.
    pub fn render_viewer_frame(
        &mut self,
        state: &ViewerState,
        opts: &RenderOptions,
        theme: &Theme,
        max_tiles_per_page: usize,
    ) -> Result<(LayoutHitMap, GpuFrameStats), String> {
        if self.is_context_lost() {
            return Err("GPU context lost".into());
        }
        let t_start = Instant::now();
        self.atlas.begin_frame();

        let full = Rect::new(0, 0, self.width as i32, self.height as i32);
        let max_tiles = max_tiles_per_page.max(1);
        let terminals = state.ordered_terminals();
        let focused_ref = state.focused_buffer().map(|b| b.terminal_ref);
        let use_multi = opts.multi_view && terminals.len() > 1;

        let visible_terms: Vec<&TerminalBuffer> = if terminals.is_empty() {
            Vec::new()
        } else if use_multi {
            let total_pages = terminals.len().div_ceil(max_tiles).max(1);
            let page = opts.tile_page.min(total_pages - 1);
            let start = page * max_tiles;
            let end = (start + max_tiles).min(terminals.len());
            terminals[start..end].to_vec()
        } else if let Some(term) = state.focused_buffer() {
            vec![term]
        } else {
            Vec::new()
        };

        let sig = LayoutSignature {
            width: self.width,
            height: self.height,
            mode_kind: 1,
            tile_count: visible_terms.len(),
            scale: opts.scale,
            show_dirty_rows: opts.show_dirty_rows,
            show_width_overlay: opts.show_width_overlay,
            show_cursor: opts.show_cursor,
            cursor_blink_on: opts.cursor_blink_on,
            respect_sync_output: opts.respect_sync_output,
            show_inspector: opts.show_inspector,
            multi_view: opts.multi_view,
            tile_page: opts.tile_page,
        };
        let mut full_redraw =
            !self.dirty_batching || self.needs_full_redraw || self.last_layout.as_ref() != Some(&sig);

        for attempt in 0..2 {
            if attempt == 1 {
                full_redraw = true;
            }
            if full_redraw {
                self.tile_cache.clear();
            }

            let mut hit = LayoutHitMap::default();
            let mut dirty_rows_drawn = 0usize;
            let mut total_visible_rows = 0usize;
            let mut new_cache = Vec::with_capacity(visible_terms.len());

            let (instances_drawn, overflow) = {
                let mut batch = GpuBatcher::new(full, &mut self.atlas, &mut self.instance_scratch);

                // 1. Top Toolbar
                let toolbar_rect = Rect::new(0, 0, full.w, TOOLBAR_H.min(full.h));
                render_toolbar(state, opts, theme, toolbar_rect, &mut batch, &mut hit);

                let body_y = toolbar_rect.bottom();
                let body_h = (full.h - body_y).max(0);
                if body_h > 0 {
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
                        render_inspector_panel(state, opts, theme, insp_rect, &mut batch);
                    }

                    // 3. Terminal Viewport
                    if visible_terms.is_empty() {
                        batch.fill_rect(viewport_rect, theme.canvas_bg, viewport_rect);
                        let msg = match &state.mode {
                            ViewerMode::Replay { source } => {
                                format!(
                                    "Replay '{source}': step forward to first grid frame (Right / Space)"
                                )
                            }
                            ViewerMode::Live { socket, .. } => {
                                format!("Connected to {socket} — waiting for initial GRID_SNAPSHOT...")
                            }
                        };
                        batch.draw_ui_text_clipped(
                            viewport_rect.x + 16,
                            viewport_rect.y + 20,
                            &msg,
                            theme.hud_muted,
                            viewport_rect,
                        );
                    } else if use_multi {
                        let (grid_cols, grid_rows) = compute_tile_grid_for(visible_terms.len());
                        let pad = 6;
                        let inner = viewport_rect.inset(pad);
                        let tile_w = ((inner.w - pad * (grid_cols - 1)) / grid_cols).max(1);
                        let tile_h = ((inner.h - pad * (grid_rows - 1)) / grid_rows).max(1);

                        for (i, term) in visible_terms.iter().enumerate() {
                            let tc = (i as i32) % grid_cols;
                            let tr = (i as i32) / grid_cols;
                            let tx = inner.x + tc * (tile_w + pad);
                            let ty = inner.y + tr * (tile_h + pad);
                            let tile_rect =
                                Rect::new(tx, ty, tile_w, tile_h).intersect(viewport_rect);
                            let is_focused = Some(term.terminal_ref) == focused_ref;
                            let prev = if full_redraw {
                                None
                            } else {
                                self.tile_cache.get(i)
                            };
                            if let Some((th, entry, d_rows, t_rows)) = emit_tile_batched(
                                &mut batch,
                                term,
                                tile_rect,
                                opts,
                                theme,
                                is_focused,
                                prev,
                            ) {
                                hit.tiles.push(th);
                                new_cache.push(entry);
                                dirty_rows_drawn += d_rows;
                                total_visible_rows += t_rows;
                            }
                        }
                    } else if let Some(term) = visible_terms.first() {
                        let tile_rect = viewport_rect.inset(8);
                        let prev = if full_redraw {
                            None
                        } else {
                            self.tile_cache.first()
                        };
                        if let Some((th, entry, d_rows, t_rows)) = emit_tile_batched(
                            &mut batch, term, tile_rect, opts, theme, true, prev,
                        ) {
                            hit.tiles.push(th);
                            new_cache.push(entry);
                            dirty_rows_drawn += d_rows;
                            total_visible_rows += t_rows;
                        }
                    }
                }

                (batch.instance_count, batch.atlas_overflow)
            };

            if overflow && attempt == 0 {
                self.atlas.clear_for_recovery();
                continue;
            }

            let cpu_encode_us = t_start.elapsed().as_micros() as u64;
            let gpu_submit_wait_us =
                self.submit_batch(full_redraw, theme.canvas_bg, instances_drawn)?;
            let total_frame_us = t_start.elapsed().as_micros() as u64;

            self.tile_cache = new_cache;
            self.last_layout = Some(sig);
            self.needs_full_redraw = false;

            let stats = GpuFrameStats {
                total_frame_us,
                cpu_encode_us,
                gpu_submit_wait_us,
                dirty_rows_drawn,
                total_visible_rows,
                instances_drawn,
                draw_calls: u32::from(instances_drawn > 0),
                atlas_glyph_count: self.atlas.glyph_count(),
                atlas_uploads: self.atlas.uploads_this_frame,
                atlas_hit_rate_pct: self.atlas.hit_rate_pct(),
                atlas_occupancy_pct: self.atlas.occupancy_pct(),
                full_redraw,
                memory: self.memory_usage(),
            };
            self.last_stats = stats;
            return Ok((hit, stats));
        }

        Err("glyph atlas exhausted even after reset".into())
    }

    /// Render 1..=256+ simultaneous live terminal grids with shared glyph atlas and batched
    /// dirty-row draws (no toolbar/inspector chrome; matches `render_tiled_grids_only` bit-for-bit).
    pub fn render_tiled_grids_only(
        &mut self,
        terminals: &[&TerminalBuffer],
        focused: Option<TerminalRef>,
        opts: &RenderOptions,
        theme: &Theme,
    ) -> Result<(Vec<TileHit>, GpuFrameStats), String> {
        if self.is_context_lost() {
            return Err("GPU context lost".into());
        }
        let t_start = Instant::now();
        self.atlas.begin_frame();

        let full = Rect::new(0, 0, self.width as i32, self.height as i32);
        let sig = LayoutSignature {
            width: self.width,
            height: self.height,
            mode_kind: 2,
            tile_count: terminals.len(),
            scale: opts.scale,
            show_dirty_rows: opts.show_dirty_rows,
            show_width_overlay: opts.show_width_overlay,
            show_cursor: opts.show_cursor,
            cursor_blink_on: opts.cursor_blink_on,
            respect_sync_output: opts.respect_sync_output,
            show_inspector: false,
            multi_view: true,
            tile_page: 0,
        };
        let mut full_redraw =
            !self.dirty_batching || self.needs_full_redraw || self.last_layout.as_ref() != Some(&sig);

        for attempt in 0..2 {
            if attempt == 1 {
                full_redraw = true;
            }
            if full_redraw {
                self.tile_cache.clear();
            }

            let mut hits = Vec::with_capacity(terminals.len());
            let mut new_cache = Vec::with_capacity(terminals.len());
            let mut dirty_rows_drawn = 0usize;
            let mut total_visible_rows = 0usize;

            let (instances_drawn, overflow) = {
                let mut batch = GpuBatcher::new(full, &mut self.atlas, &mut self.instance_scratch);
                if !terminals.is_empty() {
                    let (grid_cols, grid_rows) = compute_tile_grid_for(terminals.len());
                    let pad = if terminals.len() <= 16 { 6 } else { 2 };
                    let inner = full.inset(pad);
                    let tile_w = ((inner.w - pad * (grid_cols - 1)) / grid_cols).max(1);
                    let tile_h = ((inner.h - pad * (grid_rows - 1)) / grid_rows).max(1);

                    for (i, term) in terminals.iter().enumerate() {
                        let tc = (i as i32) % grid_cols;
                        let tr = (i as i32) / grid_cols;
                        let tx = inner.x + tc * (tile_w + pad);
                        let ty = inner.y + tr * (tile_h + pad);
                        let tile_rect = Rect::new(tx, ty, tile_w, tile_h).intersect(full);
                        let is_focused = Some(term.terminal_ref) == focused;
                        let prev = if full_redraw {
                            None
                        } else {
                            self.tile_cache.get(i)
                        };
                        if let Some((th, entry, d_rows, t_rows)) = emit_tile_batched(
                            &mut batch,
                            term,
                            tile_rect,
                            opts,
                            theme,
                            is_focused,
                            prev,
                        ) {
                            hits.push(th);
                            new_cache.push(entry);
                            dirty_rows_drawn += d_rows;
                            total_visible_rows += t_rows;
                        }
                    }
                }
                (batch.instance_count, batch.atlas_overflow)
            };

            if overflow && attempt == 0 {
                self.atlas.clear_for_recovery();
                continue;
            }

            let cpu_encode_us = t_start.elapsed().as_micros() as u64;
            let gpu_submit_wait_us =
                self.submit_batch(full_redraw, theme.canvas_bg, instances_drawn)?;
            let total_frame_us = t_start.elapsed().as_micros() as u64;

            self.tile_cache = new_cache;
            self.last_layout = Some(sig);
            self.needs_full_redraw = false;

            let stats = GpuFrameStats {
                total_frame_us,
                cpu_encode_us,
                gpu_submit_wait_us,
                dirty_rows_drawn,
                total_visible_rows,
                instances_drawn,
                draw_calls: u32::from(instances_drawn > 0),
                atlas_glyph_count: self.atlas.glyph_count(),
                atlas_uploads: self.atlas.uploads_this_frame,
                atlas_hit_rate_pct: self.atlas.hit_rate_pct(),
                atlas_occupancy_pct: self.atlas.occupancy_pct(),
                full_redraw,
                memory: self.memory_usage(),
            };
            self.last_stats = stats;
            return Ok((hits, stats));
        }

        Err("glyph atlas exhausted even after reset".into())
    }

    /// Submit pending atlas uploads and execute the single batched instanced draw pass into the
    /// retained `Rgba8Unorm` target texture.
    fn submit_batch(
        &mut self,
        clear_target: bool,
        clear_color: Rgb,
        instances_drawn: usize,
    ) -> Result<u64, String> {
        let ctx = self
            .ctx
            .as_mut()
            .ok_or_else(|| "GPU context lost".to_string())?;
        let t_gpu = Instant::now();

        // 1. Flush any newly rasterized shared glyph atlas tiles.
        self.atlas.flush_uploads(&ctx.queue, &ctx.atlas_texture);

        // 2. Grow instance buffer if needed and upload dirty-region batch.
        if instances_drawn > ctx.instance_capacity {
            let new_cap = instances_drawn.next_power_of_two().max(INITIAL_INSTANCE_CAPACITY);
            ctx.instance_buffer = ctx.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("hexomux-instance-buffer"),
                size: (new_cap as u64) * INSTANCE_STRIDE,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            ctx.instance_capacity = new_cap;
        }
        if !self.instance_scratch.is_empty() {
            ctx.queue
                .write_buffer(&ctx.instance_buffer, 0, &self.instance_scratch);
        }

        // 3. Skip GPU pass completely if retained target needs neither clear nor draws.
        if !clear_target && instances_drawn == 0 {
            return Ok(t_gpu.elapsed().as_micros() as u64);
        }

        let load = if clear_target {
            wgpu::LoadOp::Clear(wgpu::Color {
                r: f64::from(clear_color.r) / 255.0,
                g: f64::from(clear_color.g) / 255.0,
                b: f64::from(clear_color.b) / 255.0,
                a: 1.0,
            })
        } else {
            wgpu::LoadOp::Load
        };

        let mut encoder = ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("hexomux-batch-encoder"),
            });
        {
            let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("hexomux-batched-dirty-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &ctx.target_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            if instances_drawn > 0 {
                rpass.set_pipeline(&ctx.quad_pipeline);
                rpass.set_bind_group(0, &ctx.quad_bind_group, &[]);
                rpass.set_vertex_buffer(0, ctx.instance_buffer.slice(..));
                rpass.draw(0..6, 0..(instances_drawn as u32));
            }
        }
        ctx.queue.submit(std::iter::once(encoder.finish()));
        ctx.device.poll(wgpu::Maintain::Wait);
        Ok(t_gpu.elapsed().as_micros() as u64)
    }

    /// Read back the retained GPU `Rgba8Unorm` compositing target into a CPU [`PixelBuffer`]
    /// for headless PNG export and pixel-exact visual diffing against `HV1`.
    pub fn readback_to_pixel_buffer(&self) -> Result<PixelBuffer, String> {
        let ctx = self
            .ctx
            .as_ref()
            .ok_or_else(|| "GPU context lost".to_string())?;
        let mut encoder = ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("hexomux-readback-encoder"),
            });
        encoder.copy_texture_to_buffer(
            wgpu::ImageCopyTexture {
                texture: &ctx.target_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::ImageCopyBuffer {
                buffer: &ctx.readback_buffer,
                layout: wgpu::ImageDataLayout {
                    offset: 0,
                    bytes_per_row: Some(ctx.readback_padded_row),
                    rows_per_image: Some(self.height),
                },
            },
            wgpu::Extent3d {
                width: self.width,
                height: self.height,
                depth_or_array_layers: 1,
            },
        );
        ctx.queue.submit(std::iter::once(encoder.finish()));

        let slice = ctx.readback_buffer.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        ctx.device.poll(wgpu::Maintain::Wait);
        rx.recv()
            .map_err(|e| format!("readback recv: {e}"))?
            .map_err(|e| format!("readback map_async: {e}"))?;

        let data = slice.get_mapped_range();
        let mut out = PixelBuffer::new(self.width, self.height, Rgb::new(0, 0, 0));
        let stride = ctx.readback_padded_row as usize;
        let w = self.width as usize;
        let h = self.height as usize;
        let full = out.bounds();
        for y in 0..h {
            let row_bytes = &data[y * stride..y * stride + w * 4];
            for x in 0..w {
                let off = x * 4;
                let c = Rgb::new(row_bytes[off], row_bytes[off + 1], row_bytes[off + 2]);
                out.set_pixel_clipped(x as i32, y as i32, c, full);
            }
        }
        drop(data);
        ctx.readback_buffer.unmap();
        Ok(out)
    }
}

/// Emit either a full tile or an exact dirty-row incremental batch for one terminal tile.
#[allow(clippy::type_complexity)]
fn emit_tile_batched(
    batch: &mut GpuBatcher<'_>,
    term: &TerminalBuffer,
    tile_rect: Rect,
    opts: &RenderOptions,
    theme: &Theme,
    is_focused: bool,
    prev: Option<&TileCacheEntry>,
) -> Option<(TileHit, TileCacheEntry, usize, usize)> {
    if tile_rect.w < 16 || tile_rect.h < TILE_HEADER_H + 8 {
        return None;
    }

    let grid = term.presented(opts.respect_sync_output);
    let reverse_video = (grid.modes.0 & TerminalModes::REVERSE_VIDEO) != 0;
    let (base_fg, base_bg) = if reverse_video {
        (theme.default_bg, theme.default_fg)
    } else {
        (theme.default_fg, theme.default_bg)
    };

    let border_col = if term.sync_pending && opts.respect_sync_output {
        theme.sync_badge
    } else if is_focused {
        theme.hud_border_active
    } else {
        theme.hud_border
    };

    let header_rect = Rect::new(
        tile_rect.x + 1,
        tile_rect.y + 1,
        tile_rect.w - 2,
        TILE_HEADER_H,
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
    let grid_rect = Rect::new(
        origin_x,
        origin_y,
        i32::from(grid.cols) * cell_w,
        i32::from(grid.rows) * cell_h,
    );
    let eff_clip = grid_rect.intersect(grid_clip).intersect(batch.bounds);

    let can_incremental = prev.is_some_and(|p| {
        p.terminal_ref == term.terminal_ref
            && p.tile_rect == tile_rect
            && p.cols == grid.cols
            && p.rows == grid.rows
            && p.screen == grid.screen
            && p.reverse_video == reverse_video
            && grid.frame_seq >= p.frame_seq
            && (!grid.was_snapshot || grid.frame_seq == p.frame_seq)
    });

    let total_visible_rows = count_visible_rows(grid, origin_y, cell_h, eff_clip);
    let mut dirty_rows_drawn = 0usize;

    if !can_incremental {
        // Full tile paint
        batch.fill_rect(tile_rect, theme.default_bg, tile_rect);
        draw_tile_header(batch, term, grid, header_rect, opts, theme, is_focused);

        if !eff_clip.is_empty() {
            batch.fill_rect(eff_clip, base_bg, eff_clip);
            for r_idx in 0..grid.rows_data.len() {
                let ry = origin_y + (r_idx as i32) * cell_h;
                if ry >= eff_clip.bottom() || ry + cell_h <= eff_clip.y {
                    continue;
                }
                batch.draw_grid_row(
                    grid, r_idx, origin_x, origin_y, grid_clip, eff_clip, opts, theme, base_fg,
                    base_bg, is_focused, false,
                );
                dirty_rows_drawn += 1;
            }
        }
        let grid_outline = Rect::new(
            origin_x - 1,
            origin_y - 1,
            i32::from(grid.cols) * cell_w + 2,
            i32::from(grid.rows) * cell_h + 2,
        );
        batch.stroke_rect(grid_outline, theme.hud_border, grid_clip);
        batch.stroke_rect(tile_rect, border_col, tile_rect);
    } else if let Some(p) = prev {
        // Incremental dirty-row update on retained GPU target
        let header_changed = p.frame_seq != grid.frame_seq
            || p.title != grid.title
            || p.sync_pending != term.sync_pending
            || p.sync_buffered_frames != term.sync_buffered_frames
            || p.is_focused != is_focused;
        if header_changed {
            draw_tile_header(batch, term, grid, header_rect, opts, theme, is_focused);
        }

        let border_changed =
            p.is_focused != is_focused || p.sync_pending != term.sync_pending;
        if border_changed {
            batch.stroke_rect(tile_rect, border_col, tile_rect);
        }

        // Exact dirty row set via monotonic `row_modified_seq > p.frame_seq` + cursor/inspect/dirty overlay diffs
        let mut rows_to_redraw: Vec<u16> = Vec::new();
        if grid.frame_seq > p.frame_seq {
            for (idx, &mseq) in grid.row_modified_seq.iter().enumerate() {
                if mseq > p.frame_seq {
                    rows_to_redraw.push(idx as u16);
                }
            }
            if opts.show_dirty_rows {
                rows_to_redraw.extend_from_slice(&p.prev_dirty_rows);
                rows_to_redraw.extend_from_slice(&grid.dirty_rows);
            }
        }
        if opts.show_cursor && p.cursor != grid.cursor {
            if p.cursor.row < grid.rows {
                rows_to_redraw.push(p.cursor.row);
            }
            if grid.cursor.row < grid.rows {
                rows_to_redraw.push(grid.cursor.row);
            }
        }
        let cur_inspected = if is_focused { opts.inspected_cell } else { None };
        let prev_inspected = if p.is_focused { p.inspected_cell } else { None };
        if cur_inspected != prev_inspected {
            if let Some((_, pr)) = prev_inspected {
                if pr < grid.rows {
                    rows_to_redraw.push(pr);
                }
            }
            if let Some((_, cr)) = cur_inspected {
                if cr < grid.rows {
                    rows_to_redraw.push(cr);
                }
            }
        }
        rows_to_redraw.sort_unstable();
        rows_to_redraw.dedup();

        if !eff_clip.is_empty() && !rows_to_redraw.is_empty() {
            for r in rows_to_redraw {
                let r_idx = usize::from(r);
                let ry = origin_y + (r_idx as i32) * cell_h;
                if ry >= eff_clip.bottom() || ry + cell_h <= eff_clip.y {
                    continue;
                }
                batch.draw_grid_row(
                    grid, r_idx, origin_x, origin_y, grid_clip, eff_clip, opts, theme, base_fg,
                    base_bg, is_focused, true,
                );
                dirty_rows_drawn += 1;
            }
        }
    }

    let entry = TileCacheEntry {
        terminal_ref: term.terminal_ref,
        tile_rect,
        cols: grid.cols,
        rows: grid.rows,
        screen: grid.screen,
        reverse_video,
        frame_seq: grid.frame_seq,
        cursor: grid.cursor,
        title: grid.title.clone(),
        sync_pending: term.sync_pending,
        sync_buffered_frames: term.sync_buffered_frames,
        is_focused,
        inspected_cell: opts.inspected_cell,
        prev_dirty_rows: grid.dirty_rows.clone(),
    };
    let hit = TileHit {
        terminal_ref: term.terminal_ref,
        tile_rect,
        grid_clip,
        origin_x,
        origin_y,
        cell_w,
        cell_h,
        cols: grid.cols,
        rows: grid.rows,
    };
    Some((hit, entry, dirty_rows_drawn, total_visible_rows))
}

fn draw_tile_header(
    batch: &mut GpuBatcher<'_>,
    term: &TerminalBuffer,
    grid: &GridPresentation,
    header_rect: Rect,
    opts: &RenderOptions,
    theme: &Theme,
    is_focused: bool,
) {
    batch.fill_rect(header_rect, theme.hud_bg, header_rect);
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
    batch.draw_ui_text_clipped(
        header_rect.x + 6,
        header_rect.y + 2,
        &header_text,
        text_col,
        header_rect,
    );
}

fn count_visible_rows(grid: &GridPresentation, origin_y: i32, cell_h: i32, eff_clip: Rect) -> usize {
    if eff_clip.is_empty() {
        return 0;
    }
    let mut count = 0usize;
    for r_idx in 0..grid.rows_data.len() {
        let ry = origin_y + (r_idx as i32) * cell_h;
        if ry < eff_clip.bottom() && ry + cell_h > eff_clip.y {
            count += 1;
        }
    }
    count
}

fn create_gpu_context(
    width: u32,
    height: u32,
    atlas_w: u32,
    atlas_h: u32,
    allow_fallback: bool,
    compatible_surface: Option<&wgpu::Surface<'_>>,
) -> Result<(GpuContext, GpuAdapterInfo), String> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::all(),
        ..Default::default()
    });
    let adapter = request_adapter(&instance, compatible_surface, allow_fallback)?;
    build_context_from_adapter(instance, adapter, width, height, atlas_w, atlas_h)
}

fn create_gpu_context_with_surface(
    instance: wgpu::Instance,
    surface: &wgpu::Surface<'_>,
    width: u32,
    height: u32,
    atlas_w: u32,
    atlas_h: u32,
    allow_fallback: bool,
) -> Result<(GpuContext, GpuAdapterInfo, wgpu::SurfaceConfiguration), String> {
    let adapter = request_adapter(&instance, Some(surface), allow_fallback)?;
    let caps = surface.get_capabilities(&adapter);
    let format = caps
        .formats
        .iter()
        .copied()
        .find(|f| matches!(f, wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm))
        .or_else(|| caps.formats.first().copied())
        .ok_or_else(|| "surface has no supported formats".to_string())?;
    let present_mode = if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
        wgpu::PresentMode::Mailbox
    } else if caps.present_modes.contains(&wgpu::PresentMode::Fifo) {
        wgpu::PresentMode::Fifo
    } else {
        caps.present_modes
            .first()
            .copied()
            .unwrap_or(wgpu::PresentMode::Fifo)
    };
    let alpha_mode = caps
        .alpha_modes
        .first()
        .copied()
        .unwrap_or(wgpu::CompositeAlphaMode::Opaque);
    let surf_cfg = wgpu::SurfaceConfiguration {
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        format,
        width: width.max(1),
        height: height.max(1),
        present_mode,
        alpha_mode,
        view_formats: vec![],
        desired_maximum_frame_latency: 2,
    };

    let (ctx, info) =
        build_context_from_adapter(instance, adapter, width, height, atlas_w, atlas_h)?;
    Ok((ctx, info, surf_cfg))
}

fn request_adapter(
    instance: &wgpu::Instance,
    compatible_surface: Option<&wgpu::Surface<'_>>,
    allow_fallback: bool,
) -> Result<wgpu::Adapter, String> {
    // First attempt hardware GPU adapter
    let hw = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        compatible_surface,
        force_fallback_adapter: false,
    }));
    if let Some(a) = hw {
        return Ok(a);
    }
    if allow_fallback {
        let fb = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface,
            force_fallback_adapter: true,
        }));
        if let Some(a) = fb {
            return Ok(a);
        }
    }
    Err("no compatible wgpu adapter found (install Vulkan ICD such as mesa-vulkan-drivers for headless Linux)".into())
}

fn build_context_from_adapter(
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    width: u32,
    height: u32,
    atlas_w: u32,
    atlas_h: u32,
) -> Result<(GpuContext, GpuAdapterInfo), String> {
    let raw_info = adapter.get_info();
    let adapter_info = GpuAdapterInfo {
        name: raw_info.name,
        backend: format!("{:?}", raw_info.backend),
        device_type: format!("{:?}", raw_info.device_type),
        driver: raw_info.driver,
        driver_info: raw_info.driver_info,
    };

    let (device, queue) = pollster::block_on(adapter.request_device(
        &wgpu::DeviceDescriptor {
            label: Some("hexomux-wgpu-device"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::downlevel_webgl2_defaults()
                .using_resolution(adapter.limits()),
            memory_hints: wgpu::MemoryHints::Performance,
        },
        None,
    ))
    .map_err(|e| format!("wgpu request_device: {e}"))?;

    let uncaptured_error_flag = Arc::new(AtomicBool::new(false));
    let flag_clone = Arc::clone(&uncaptured_error_flag);
    device.on_uncaptured_error(Box::new(move |_err| {
        flag_clone.store(true, Ordering::Release);
    }));

    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("hexomux-quad-shader"),
        source: wgpu::ShaderSource::Wgsl(include_str!("shader.wgsl").into()),
    });

    let viewport_uniform_buf = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("hexomux-viewport-uniform"),
        size: 16,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    write_viewport_uniform(&queue, &viewport_uniform_buf, width, height);

    let atlas_texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("hexomux-shared-glyph-atlas"),
        size: wgpu::Extent3d {
            width: atlas_w.max(256),
            height: atlas_h.max(256),
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let atlas_view = atlas_texture.create_view(&wgpu::TextureViewDescriptor::default());
    let atlas_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("hexomux-atlas-nearest-sampler"),
        address_mode_u: wgpu::AddressMode::ClampToEdge,
        address_mode_v: wgpu::AddressMode::ClampToEdge,
        address_mode_w: wgpu::AddressMode::ClampToEdge,
        mag_filter: wgpu::FilterMode::Nearest,
        min_filter: wgpu::FilterMode::Nearest,
        mipmap_filter: wgpu::FilterMode::Nearest,
        ..Default::default()
    });

    let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("hexomux-quad-bgl"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 2,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
        ],
    });

    let quad_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("hexomux-quad-bg"),
        layout: &bind_group_layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: viewport_uniform_buf.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(&atlas_view),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::Sampler(&atlas_sampler),
            },
        ],
    });

    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("hexomux-quad-pipeline-layout"),
        bind_group_layouts: &[&bind_group_layout],
        push_constant_ranges: &[],
    });

    let instance_attrs = [
        wgpu::VertexAttribute {
            offset: 0,
            shader_location: 0,
            format: wgpu::VertexFormat::Float32x4,
        },
        wgpu::VertexAttribute {
            offset: 16,
            shader_location: 1,
            format: wgpu::VertexFormat::Float32x4,
        },
        wgpu::VertexAttribute {
            offset: 32,
            shader_location: 2,
            format: wgpu::VertexFormat::Float32x4,
        },
        wgpu::VertexAttribute {
            offset: 48,
            shader_location: 3,
            format: wgpu::VertexFormat::Uint32,
        },
    ];

    let quad_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("hexomux-quad-pipeline"),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("quad_vs"),
            buffers: &[wgpu::VertexBufferLayout {
                array_stride: INSTANCE_STRIDE,
                step_mode: wgpu::VertexStepMode::Instance,
                attributes: &instance_attrs,
            }],
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("quad_fs"),
            targets: &[Some(wgpu::ColorTargetState {
                format: TARGET_FORMAT,
                blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                write_mask: wgpu::ColorWrites::ALL,
            })],
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        }),
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            strip_index_format: None,
            front_face: wgpu::FrontFace::Ccw,
            cull_mode: None,
            polygon_mode: wgpu::PolygonMode::Fill,
            unclipped_depth: false,
            conservative: false,
        },
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview: None,
        cache: None,
    });

    let (target_texture, target_view) = create_target_texture(&device, width, height);
    let (readback_buffer, readback_padded_row) = create_readback_buffer(&device, width, height);

    let instance_buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("hexomux-instance-buffer"),
        size: (INITIAL_INSTANCE_CAPACITY as u64) * INSTANCE_STRIDE,
        usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });

    let blit_uniform_buf = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("hexomux-blit-uniform"),
        size: 16,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });

    let blit_bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("hexomux-blit-bgl"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 2,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
        ],
    });
    let blit_bind_group = create_blit_bind_group(
        &device,
        &blit_bind_group_layout,
        &target_view,
        &blit_uniform_buf,
    );

    let ctx = GpuContext {
        _instance: instance,
        device,
        queue,
        quad_pipeline,
        quad_bind_group,
        viewport_uniform_buf,
        atlas_texture,
        target_texture,
        target_view,
        instance_buffer,
        instance_capacity: INITIAL_INSTANCE_CAPACITY,
        readback_buffer,
        readback_padded_row,
        blit_shader: shader,
        blit_bind_group_layout,
        blit_bind_group,
        blit_uniform_buf,
        blit_pipeline: None,
        uncaptured_error_flag,
    };
    Ok((ctx, adapter_info))
}

fn create_target_texture(
    device: &wgpu::Device,
    width: u32,
    height: u32,
) -> (wgpu::Texture, wgpu::TextureView) {
    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("hexomux-retained-target"),
        size: wgpu::Extent3d {
            width: width.max(1),
            height: height.max(1),
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: TARGET_FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
    (tex, view)
}

fn create_readback_buffer(device: &wgpu::Device, width: u32, height: u32) -> (wgpu::Buffer, u32) {
    let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let unpadded = width.max(1) * 4;
    let padded = unpadded.div_ceil(align) * align;
    let size = u64::from(padded) * u64::from(height.max(1));
    let buf = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("hexomux-readback-staging"),
        size,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    (buf, padded)
}

fn create_blit_bind_group(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    target_view: &wgpu::TextureView,
    blit_uniform_buf: &wgpu::Buffer,
) -> wgpu::BindGroup {
    let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("hexomux-blit-sampler"),
        mag_filter: wgpu::FilterMode::Nearest,
        min_filter: wgpu::FilterMode::Nearest,
        ..Default::default()
    });
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("hexomux-blit-bg"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(target_view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(&sampler),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: blit_uniform_buf.as_entire_binding(),
            },
        ],
    })
}

fn create_blit_pipeline(
    device: &wgpu::Device,
    shader: &wgpu::ShaderModule,
    layout: &wgpu::BindGroupLayout,
    surface_format: wgpu::TextureFormat,
) -> wgpu::RenderPipeline {
    let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("hexomux-blit-pipeline-layout"),
        bind_group_layouts: &[layout],
        push_constant_ranges: &[],
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("hexomux-blit-pipeline"),
        layout: Some(&pl),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("blit_vs"),
            buffers: &[],
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some("blit_fs"),
            targets: &[Some(wgpu::ColorTargetState {
                format: surface_format,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview: None,
        cache: None,
    })
}

fn write_viewport_uniform(queue: &wgpu::Queue, buf: &wgpu::Buffer, width: u32, height: u32) {
    let mut bytes = [0u8; 16];
    bytes[0..4].copy_from_slice(&(width.max(1) as f32).to_le_bytes());
    bytes[4..8].copy_from_slice(&(height.max(1) as f32).to_le_bytes());
    queue.write_buffer(buf, 0, &bytes);
}
