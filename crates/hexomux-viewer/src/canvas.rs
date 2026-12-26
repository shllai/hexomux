use std::io::Cursor;
use std::path::Path;

use crate::palette::Rgb;

/// Axis-aligned integer rectangle in pixel coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub const fn right(self) -> i32 {
        self.x.saturating_add(self.w)
    }

    pub const fn bottom(self) -> i32 {
        self.y.saturating_add(self.h)
    }

    pub const fn is_empty(self) -> bool {
        self.w <= 0 || self.h <= 0
    }

    pub const fn contains(self, px: i32, py: i32) -> bool {
        !self.is_empty() && px >= self.x && px < self.right() && py >= self.y && py < self.bottom()
    }

    pub fn intersect(self, other: Self) -> Self {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = self.right().min(other.right());
        let y1 = self.bottom().min(other.bottom());
        Self {
            x: x0,
            y: y0,
            w: (x1 - x0).max(0),
            h: (y1 - y0).max(0),
        }
    }

    pub fn inset(self, pad: i32) -> Self {
        Self {
            x: self.x + pad,
            y: self.y + pad,
            w: (self.w - pad * 2).max(0),
            h: (self.h - pad * 2).max(0),
        }
    }
}

/// Pure-Rust software framebuffer storing packed `0x00RR_GGBB` pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PixelBuffer {
    width: u32,
    height: u32,
    pixels: Vec<u32>,
}

impl PixelBuffer {
    pub fn new(width: u32, height: u32, fill: Rgb) -> Self {
        let len = (width as usize).saturating_mul(height as usize);
        Self {
            width,
            height,
            pixels: vec![fill.to_u32(); len],
        }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn bounds(&self) -> Rect {
        Rect::new(0, 0, self.width as i32, self.height as i32)
    }

    pub fn pixels(&self) -> &[u32] {
        &self.pixels
    }

    pub fn clear(&mut self, color: Rgb) {
        self.pixels.fill(color.to_u32());
    }

    pub fn resize(&mut self, width: u32, height: u32, fill: Rgb) {
        if self.width == width && self.height == height {
            return;
        }
        self.width = width;
        self.height = height;
        let len = (width as usize).saturating_mul(height as usize);
        self.pixels.resize(len, fill.to_u32());
        self.pixels.fill(fill.to_u32());
    }

    pub fn pixel_at(&self, x: u32, y: u32) -> Option<Rgb> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let idx = (y as usize) * (self.width as usize) + (x as usize);
        self.pixels.get(idx).copied().map(Rgb::from_u32)
    }

    #[inline]
    pub fn set_pixel_clipped(&mut self, x: i32, y: i32, color: Rgb, clip: Rect) {
        let eff = clip.intersect(self.bounds());
        if !eff.contains(x, y) {
            return;
        }
        let idx = (y as usize) * (self.width as usize) + (x as usize);
        if let Some(slot) = self.pixels.get_mut(idx) {
            *slot = color.to_u32();
        }
    }

    #[inline]
    pub fn blend_pixel_clipped(&mut self, x: i32, y: i32, color: Rgb, alpha: u8, clip: Rect) {
        let eff = clip.intersect(self.bounds());
        if !eff.contains(x, y) {
            return;
        }
        let idx = (y as usize) * (self.width as usize) + (x as usize);
        if let Some(slot) = self.pixels.get_mut(idx) {
            let dst = Rgb::from_u32(*slot);
            *slot = Rgb::blend(dst, color, alpha).to_u32();
        }
    }

    pub fn fill_rect_clipped(&mut self, rect: Rect, color: Rgb, clip: Rect) {
        let eff = rect.intersect(clip).intersect(self.bounds());
        if eff.is_empty() {
            return;
        }
        let packed = color.to_u32();
        let stride = self.width as usize;
        let x0 = eff.x as usize;
        let x1 = eff.right() as usize;
        for y in (eff.y as usize)..(eff.bottom() as usize) {
            let row_start = y * stride;
            self.pixels[row_start + x0..row_start + x1].fill(packed);
        }
    }

    pub fn blend_rect_clipped(&mut self, rect: Rect, color: Rgb, alpha: u8, clip: Rect) {
        let eff = rect.intersect(clip).intersect(self.bounds());
        if eff.is_empty() {
            return;
        }
        let stride = self.width as usize;
        let x0 = eff.x as usize;
        let x1 = eff.right() as usize;
        for y in (eff.y as usize)..(eff.bottom() as usize) {
            let row_start = y * stride;
            for slot in &mut self.pixels[row_start + x0..row_start + x1] {
                let dst = Rgb::from_u32(*slot);
                *slot = Rgb::blend(dst, color, alpha).to_u32();
            }
        }
    }

    pub fn stroke_rect_clipped(&mut self, rect: Rect, color: Rgb, clip: Rect) {
        if rect.is_empty() {
            return;
        }
        self.fill_rect_clipped(Rect::new(rect.x, rect.y, rect.w, 1), color, clip);
        self.fill_rect_clipped(Rect::new(rect.x, rect.bottom() - 1, rect.w, 1), color, clip);
        self.fill_rect_clipped(Rect::new(rect.x, rect.y, 1, rect.h), color, clip);
        self.fill_rect_clipped(Rect::new(rect.right() - 1, rect.y, 1, rect.h), color, clip);
    }

    pub fn draw_hline_clipped(&mut self, x: i32, y: i32, len: i32, color: Rgb, clip: Rect) {
        self.fill_rect_clipped(Rect::new(x, y, len, 1), color, clip);
    }

    pub fn draw_vline_clipped(&mut self, x: i32, y: i32, len: i32, color: Rgb, clip: Rect) {
        self.fill_rect_clipped(Rect::new(x, y, 1, len), color, clip);
    }

    /// Encode this framebuffer as an RGB8 PNG byte vector.
    pub fn encode_png(&self) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(Cursor::new(&mut out), self.width, self.height);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder
                .write_header()
                .map_err(|e| format!("png write_header: {e}"))?;
            let mut rgb = Vec::with_capacity(self.pixels.len() * 3);
            for &px in &self.pixels {
                rgb.push(((px >> 16) & 0xFF) as u8);
                rgb.push(((px >> 8) & 0xFF) as u8);
                rgb.push((px & 0xFF) as u8);
            }
            writer
                .write_image_data(&rgb)
                .map_err(|e| format!("png write_image_data: {e}"))?;
        }
        Ok(out)
    }

    /// Save this framebuffer as a PNG image file.
    pub fn save_png(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("create_dir_all {}: {e}", parent.display()))?;
            }
        }
        let png_bytes = self.encode_png()?;
        std::fs::write(path, png_bytes).map_err(|e| format!("write {}: {e}", path.display()))
    }
}
