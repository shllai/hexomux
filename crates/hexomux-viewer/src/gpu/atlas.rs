use std::collections::HashMap;

use crate::canvas::{PixelBuffer, Rect};
use crate::font::{
    draw_bitmap_8x16, draw_combining_mark, draw_grapheme_reference, draw_unknown_narrow,
    draw_wide_char_reference, glyph_8x16, CELL_H, CELL_W,
};
use crate::palette::Rgb;

/// Pixel region allocated inside the shared GPU glyph atlas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtlasRegion {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    /// `1` = monochrome alpha mask (tinted by instance color), `2` = pre-colored RGBA sprite.
    pub mode: u32,
}

/// Deduplicated lookup key for glyphs shared across all visible terminal grids.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AtlasKey {
    /// Standard narrow 8x16 bitmap glyph (ASCII, box drawing, block symbols).
    /// Color-independent: shared across all terminals and all foreground/background colors.
    MonoChar {
        ch: char,
        scale: u8,
        bold: bool,
        italic: bool,
    },
    /// Fallback framed `?` glyph for unmapped narrow Unicode scalars.
    UnknownNarrow { scale: u8 },
    /// Single-width grapheme cluster (base char + combining diacritics). Color-independent.
    NarrowGrapheme {
        text: String,
        scale: u8,
        bold: bool,
        italic: bool,
    },
    /// Double-width CJK / Hangul / Kana / fullwidth scalar reference glyph (16x16 * scale).
    WideChar {
        ch: char,
        fg: (u8, u8, u8),
        bg: (u8, u8, u8),
        scale: u8,
        bold: bool,
    },
    /// Double-width emoji / ZWJ / flag / keycap grapheme reference glyph (16x16 * scale).
    WideGrapheme {
        text: String,
        fg: (u8, u8, u8),
        bg: (u8, u8, u8),
        scale: u8,
        bold: bool,
        italic: bool,
    },
}

/// Pending RGBA8 upload queued for `wgpu::Queue::write_texture` before the render pass.
#[derive(Debug, Clone)]
pub struct AtlasUpload {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub rgba: Vec<u8>,
}

/// Shared CPU-tracked shelf-packed glyph atlas backed by a single `wgpu::Texture` (`Rgba8Unorm`).
///
/// One atlas instance serves ALL simultaneously visible terminal grids (1, 16, 64, 100+).
pub struct GlyphAtlas {
    width: u32,
    height: u32,
    cursor_x: u32,
    cursor_y: u32,
    shelf_h: u32,
    used_pixels: u64,
    entries: HashMap<AtlasKey, AtlasRegion>,
    pending_uploads: Vec<AtlasUpload>,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub uploads_this_frame: u64,
    pub resets: u64,
}

impl GlyphAtlas {
    pub const DEFAULT_WIDTH: u32 = 1024;
    pub const DEFAULT_HEIGHT: u32 = 1024;

    pub fn new(width: u32, height: u32) -> Self {
        let mut atlas = Self {
            width: width.max(256),
            height: height.max(256),
            cursor_x: 0,
            cursor_y: 0,
            shelf_h: 0,
            used_pixels: 0,
            entries: HashMap::with_capacity(512),
            pending_uploads: Vec::with_capacity(64),
            cache_hits: 0,
            cache_misses: 0,
            uploads_this_frame: 0,
            resets: 0,
        };
        atlas.seed_white_pixel();
        atlas
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn texture_bytes(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height) * 4
    }

    pub fn glyph_count(&self) -> usize {
        self.entries.len()
    }

    pub fn occupancy_pct(&self) -> f64 {
        let total = u64::from(self.width) * u64::from(self.height);
        if total == 0 {
            0.0
        } else {
            (self.used_pixels as f64 / total as f64) * 100.0
        }
    }

    pub fn hit_rate_pct(&self) -> f64 {
        let total = self.cache_hits + self.cache_misses;
        if total == 0 {
            100.0
        } else {
            (self.cache_hits as f64 / total as f64) * 100.0
        }
    }

    pub fn begin_frame(&mut self) {
        self.uploads_this_frame = 0;
    }

    /// Clear all cached mappings and re-seed the 1x1 white texel (used on context loss recovery
    /// or atlas overflow compaction).
    pub fn clear_for_recovery(&mut self) {
        self.entries.clear();
        self.pending_uploads.clear();
        self.cursor_x = 0;
        self.cursor_y = 0;
        self.shelf_h = 0;
        self.used_pixels = 0;
        self.resets += 1;
        self.seed_white_pixel();
    }

    fn seed_white_pixel(&mut self) {
        // Reserve (0, 0, 2, 2) with opaque white for solid/blended quads.
        self.cursor_x = 2;
        self.cursor_y = 0;
        self.shelf_h = 2;
        self.used_pixels = 4;
        self.pending_uploads.push(AtlasUpload {
            x: 0,
            y: 0,
            w: 2,
            h: 2,
            rgba: vec![255; 16],
        });
    }

    /// Look up or rasterize + pack a glyph into the shared atlas.
    ///
    /// Returns `Some(region)` on hit/allocation, or `None` if the atlas ran out of shelf space
    /// (caller should clear/reset and trigger a full redraw).
    pub fn get_or_insert(&mut self, key: &AtlasKey) -> Option<AtlasRegion> {
        if let Some(&region) = self.entries.get(key) {
            self.cache_hits += 1;
            return Some(region);
        }
        self.cache_misses += 1;

        let (w, h, mode, rgba) = rasterize_key(key);
        let (ax, ay) = self.alloc_rect(w, h)?;

        let region = AtlasRegion {
            x: ax,
            y: ay,
            w,
            h,
            mode,
        };
        self.entries.insert(key.clone(), region);
        self.pending_uploads.push(AtlasUpload {
            x: ax,
            y: ay,
            w,
            h,
            rgba,
        });
        self.used_pixels += u64::from(w) * u64::from(h);
        Some(region)
    }

    fn alloc_rect(&mut self, w: u32, h: u32) -> Option<(u32, u32)> {
        // 1px border pad prevents any edge bleeding between adjacent slots.
        let pw = w + 1;
        let ph = h + 1;
        if pw > self.width || ph > self.height {
            return None;
        }
        if self.cursor_x + pw > self.width {
            self.cursor_x = 0;
            self.cursor_y = self.cursor_y.saturating_add(self.shelf_h);
            self.shelf_h = 0;
        }
        if self.cursor_y + ph > self.height {
            return None;
        }
        let x = self.cursor_x;
        let y = self.cursor_y;
        self.cursor_x += pw;
        self.shelf_h = self.shelf_h.max(ph);
        Some((x, y))
    }

    /// Flush all pending rasterized glyph uploads to the GPU `Rgba8Unorm` atlas texture.
    pub fn flush_uploads(&mut self, queue: &wgpu::Queue, texture: &wgpu::Texture) {
        if self.pending_uploads.is_empty() {
            return;
        }
        for up in self.pending_uploads.drain(..) {
            queue.write_texture(
                wgpu::ImageCopyTexture {
                    texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d {
                        x: up.x,
                        y: up.y,
                        z: 0,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                &up.rgba,
                wgpu::ImageDataLayout {
                    offset: 0,
                    bytes_per_row: Some(up.w * 4),
                    rows_per_image: Some(up.h),
                },
                wgpu::Extent3d {
                    width: up.w,
                    height: up.h,
                    depth_or_array_layers: 1,
                },
            );
            self.uploads_this_frame += 1;
        }
    }
}

/// Rasterize one [`AtlasKey`] using the exact `HV1` software reference font routines so that
/// GPU glyph bitmaps match the software reference renderer bit-for-bit.
fn rasterize_key(key: &AtlasKey) -> (u32, u32, u32, Vec<u8>) {
    match key {
        AtlasKey::MonoChar {
            ch,
            scale,
            bold,
            italic,
        } => {
            let s = i32::from((*scale).max(1));
            let w = (CELL_W * s) as u32;
            let h = (CELL_H * s) as u32;
            let mut pb = PixelBuffer::new(w, h, Rgb::new(0, 0, 0));
            let clip = pb.bounds();
            if let Some(glyph) = glyph_8x16(*ch) {
                draw_bitmap_8x16(
                    &mut pb,
                    0,
                    0,
                    &glyph,
                    Rgb::new(255, 255, 255),
                    s,
                    *bold,
                    *italic,
                    clip,
                );
            } else {
                draw_unknown_narrow(&mut pb, 0, 0, Rgb::new(255, 255, 255), s, clip);
            }
            (w, h, 1, pixel_buffer_to_alpha_mask(&pb))
        }
        AtlasKey::UnknownNarrow { scale } => {
            let s = i32::from((*scale).max(1));
            let w = (CELL_W * s) as u32;
            let h = (CELL_H * s) as u32;
            let mut pb = PixelBuffer::new(w, h, Rgb::new(0, 0, 0));
            let clip = pb.bounds();
            draw_unknown_narrow(&mut pb, 0, 0, Rgb::new(255, 255, 255), s, clip);
            (w, h, 1, pixel_buffer_to_alpha_mask(&pb))
        }
        AtlasKey::NarrowGrapheme {
            text,
            scale,
            bold,
            italic,
        } => {
            let s = i32::from((*scale).max(1));
            let w = (CELL_W * s) as u32;
            let h = (CELL_H * s) as u32;
            let mut pb = PixelBuffer::new(w, h, Rgb::new(0, 0, 0));
            let clip = pb.bounds();
            let white = Rgb::new(255, 255, 255);
            let mut chars = text.chars();
            if let Some(base) = chars.next() {
                if let Some(g) = glyph_8x16(base) {
                    draw_bitmap_8x16(&mut pb, 0, 0, &g, white, s, *bold, *italic, clip);
                } else {
                    draw_unknown_narrow(&mut pb, 0, 0, white, s, clip);
                }
                for mark in chars {
                    draw_combining_mark(&mut pb, 0, 0, mark, white, s, clip);
                }
            }
            (w, h, 1, pixel_buffer_to_alpha_mask(&pb))
        }
        AtlasKey::WideChar {
            ch,
            fg,
            bg,
            scale,
            bold,
        } => {
            let s = i32::from((*scale).max(1));
            let w = (2 * CELL_W * s) as u32;
            let h = (CELL_H * s) as u32;
            let fg_rgb = Rgb::new(fg.0, fg.1, fg.2);
            let bg_rgb = Rgb::new(bg.0, bg.1, bg.2);
            let rgba = rasterize_color_sprite(w, h, |pb, clip| {
                draw_wide_char_reference(pb, 0, 0, *ch, fg_rgb, bg_rgb, s, *bold, clip);
            });
            (w, h, 2, rgba)
        }
        AtlasKey::WideGrapheme {
            text,
            fg,
            bg,
            scale,
            bold,
            italic,
        } => {
            let s = i32::from((*scale).max(1));
            let w = (2 * CELL_W * s) as u32;
            let h = (CELL_H * s) as u32;
            let fg_rgb = Rgb::new(fg.0, fg.1, fg.2);
            let bg_rgb = Rgb::new(bg.0, bg.1, bg.2);
            let rgba = rasterize_color_sprite(w, h, |pb, clip| {
                draw_grapheme_reference(
                    pb, 0, 0, text, true, fg_rgb, bg_rgb, s, *bold, *italic, clip,
                );
            });
            (w, h, 2, rgba)
        }
    }
}

fn pixel_buffer_to_alpha_mask(pb: &PixelBuffer) -> Vec<u8> {
    let mut out = Vec::with_capacity(pb.pixels().len() * 4);
    for &px in pb.pixels() {
        if px != 0 {
            out.extend_from_slice(&[255, 255, 255, 255]);
        } else {
            out.extend_from_slice(&[0, 0, 0, 0]);
        }
    }
    out
}

/// Dual-sentinel rasterization extracts an exact 1-bit transparency mask for multi-color wide glyphs
/// without modifying `HV1`'s software reference drawing code.
fn rasterize_color_sprite(w: u32, h: u32, draw: impl Fn(&mut PixelBuffer, Rect)) -> Vec<u8> {
    let sentinel_a = Rgb::new(0x01, 0x02, 0x03);
    let sentinel_b = Rgb::new(0xFE, 0xFD, 0xFC);
    let mut pb_a = PixelBuffer::new(w, h, sentinel_a);
    let mut pb_b = PixelBuffer::new(w, h, sentinel_b);
    let clip = pb_a.bounds();
    draw(&mut pb_a, clip);
    draw(&mut pb_b, clip);

    let mut out = Vec::with_capacity(pb_a.pixels().len() * 4);
    for (&pa, &pb) in pb_a.pixels().iter().zip(pb_b.pixels().iter()) {
        if pa == pb {
            let c = Rgb::from_u32(pa);
            out.extend_from_slice(&[c.r, c.g, c.b, 255]);
        } else {
            out.extend_from_slice(&[0, 0, 0, 0]);
        }
    }
    out
}
