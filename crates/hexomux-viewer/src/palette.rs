use hexomux_proto::Color;

/// 24-bit sRGB color value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    /// Pack into `0x00RR_GGBB` format used by `softbuffer` and `PixelBuffer`.
    pub const fn to_u32(self) -> u32 {
        ((self.r as u32) << 16) | ((self.g as u32) << 8) | (self.b as u32)
    }

    pub const fn from_u32(raw: u32) -> Self {
        Self {
            r: ((raw >> 16) & 0xFF) as u8,
            g: ((raw >> 8) & 0xFF) as u8,
            b: (raw & 0xFF) as u8,
        }
    }

    /// Deterministic integer alpha blend of `src` over `dst` (`alpha` in `0..=255`).
    pub const fn blend(dst: Self, src: Self, alpha: u8) -> Self {
        let a = alpha as u16;
        let inv = 255 - a;
        Self {
            r: ((src.r as u16 * a + dst.r as u16 * inv + 127) / 255) as u8,
            g: ((src.g as u16 * a + dst.g as u16 * inv + 127) / 255) as u8,
            b: ((src.b as u16 * a + dst.b as u16 * inv + 127) / 255) as u8,
        }
    }

    /// Faint (SGR 2) dims foreground halfway toward the cell background.
    pub const fn faint_toward(self, bg: Self) -> Self {
        Self::blend(bg, self, 136)
    }
}

/// Standard 16 ANSI colors (indices 0..=15).
pub const ANSI_16: [Rgb; 16] = [
    Rgb::new(0x1E, 0x22, 0x2A), // 0  Black
    Rgb::new(0xE0, 0x6C, 0x75), // 1  Red
    Rgb::new(0x98, 0xC3, 0x79), // 2  Green
    Rgb::new(0xE5, 0xC0, 0x7B), // 3  Yellow
    Rgb::new(0x61, 0xAF, 0xEF), // 4  Blue
    Rgb::new(0xC6, 0x78, 0xDD), // 5  Magenta
    Rgb::new(0x56, 0xB6, 0xC2), // 6  Cyan
    Rgb::new(0xC8, 0xCC, 0xD4), // 7  White
    Rgb::new(0x5C, 0x63, 0x70), // 8  Bright Black
    Rgb::new(0xFF, 0x7A, 0x85), // 9  Bright Red
    Rgb::new(0xA6, 0xE3, 0xA1), // 10 Bright Green
    Rgb::new(0xF9, 0xE2, 0xAF), // 11 Bright Yellow
    Rgb::new(0x89, 0xB4, 0xFA), // 12 Bright Blue
    Rgb::new(0xF5, 0xC2, 0xE7), // 13 Bright Magenta
    Rgb::new(0x94, 0xE2, 0xD5), // 14 Bright Cyan
    Rgb::new(0xFF, 0xFF, 0xFF), // 15 Bright White
];

/// xterm 6x6x6 cube channel ramp for indices 16..=231.
const CUBE_LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];

/// Resolve a 256-color palette index to sRGB.
pub const fn indexed_color(index: u8) -> Rgb {
    if index < 16 {
        ANSI_16[index as usize]
    } else if index < 232 {
        let idx = index - 16;
        let r = idx / 36;
        let g = (idx % 36) / 6;
        let b = idx % 6;
        Rgb::new(
            CUBE_LEVELS[r as usize],
            CUBE_LEVELS[g as usize],
            CUBE_LEVELS[b as usize],
        )
    } else {
        let gray = 8 + (index - 232) * 10;
        Rgb::new(gray, gray, gray)
    }
}

/// Resolve a Wire Protocol v1 [`Color`] to sRGB using `default_rgb` for [`Color::Default`].
pub const fn resolve_color(color: Color, default_rgb: Rgb) -> Rgb {
    match color {
        Color::Default => default_rgb,
        Color::Indexed(idx) => indexed_color(idx),
        Color::Rgb(r, g, b) => Rgb::new(r, g, b),
    }
}

/// Visual theme for the software reference renderer and inspector HUD.
#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub default_fg: Rgb,
    pub default_bg: Rgb,
    pub cursor_bg: Rgb,
    pub cursor_fg: Rgb,
    pub canvas_bg: Rgb,
    pub hud_bg: Rgb,
    pub hud_panel_bg: Rgb,
    pub hud_border: Rgb,
    pub hud_border_active: Rgb,
    pub hud_fg: Rgb,
    pub hud_muted: Rgb,
    pub hud_accent: Rgb,
    pub hud_button_bg: Rgb,
    pub hud_button_active: Rgb,
    pub dirty_gutter: Rgb,
    pub dirty_tint: Rgb,
    pub wide_overlay: Rgb,
    pub spacer_tail_overlay: Rgb,
    pub spacer_head_overlay: Rgb,
    pub grapheme_overlay: Rgb,
    pub wrap_overlay: Rgb,
    pub sync_badge: Rgb,
    pub alt_screen_badge: Rgb,
    pub hyperlink_accent: Rgb,
    pub inspect_outline: Rgb,
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            default_fg: Rgb::new(0xE2, 0xE8, 0xF0),
            default_bg: Rgb::new(0x11, 0x15, 0x1C),
            cursor_bg: Rgb::new(0xF5, 0xE0, 0xDC),
            cursor_fg: Rgb::new(0x11, 0x15, 0x1C),
            canvas_bg: Rgb::new(0x0B, 0x0E, 0x14),
            hud_bg: Rgb::new(0x16, 0x1B, 0x24),
            hud_panel_bg: Rgb::new(0x14, 0x19, 0x22),
            hud_border: Rgb::new(0x2B, 0x34, 0x45),
            hud_border_active: Rgb::new(0x61, 0xAF, 0xEF),
            hud_fg: Rgb::new(0xE6, 0xED, 0xF3),
            hud_muted: Rgb::new(0x8B, 0x94, 0x9E),
            hud_accent: Rgb::new(0x79, 0xC0, 0xFF),
            hud_button_bg: Rgb::new(0x21, 0x28, 0x36),
            hud_button_active: Rgb::new(0x2A, 0x4D, 0x7A),
            dirty_gutter: Rgb::new(0xF5, 0x9E, 0x0B),
            dirty_tint: Rgb::new(0xF5, 0x9E, 0x0B),
            wide_overlay: Rgb::new(0x38, 0xBD, 0xF8),
            spacer_tail_overlay: Rgb::new(0x64, 0x74, 0x8B),
            spacer_head_overlay: Rgb::new(0xFB, 0x71, 0x85),
            grapheme_overlay: Rgb::new(0xE8, 0x79, 0xF9),
            wrap_overlay: Rgb::new(0x34, 0xD3, 0x99),
            sync_badge: Rgb::new(0xFB, 0xBF, 0x24),
            alt_screen_badge: Rgb::new(0xA7, 0x8B, 0xFA),
            hyperlink_accent: Rgb::new(0x38, 0xBD, 0xF8),
            inspect_outline: Rgb::new(0x22, 0xD3, 0xEE),
        }
    }
}
