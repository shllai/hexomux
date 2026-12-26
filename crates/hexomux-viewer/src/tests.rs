use std::io::Cursor;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use hexomux_mock::server::{MockServer, MockServerConfig};
use hexomux_proto::{
    Cell, CellAttrs, CellStyle, CellWidth, Color, CursorShape, CursorState, DirtyRow, GridRow,
    KeyCode, KeyEventKind, Message, Modifiers, ScreenKind, TerminalModes, TerminalRef,
    DEFAULT_MAX_FRAME_PAYLOAD_LEN,
};

use crate::canvas::{PixelBuffer, Rect};
use crate::font::{CELL_H, CELL_W};
use crate::live::{LiveClient, LiveClientConfig};
use crate::palette::{indexed_color, resolve_color, Rgb, Theme};
use crate::renderer::{render_terminal_grid, render_viewer_frame, RenderOptions};
use crate::replay::{
    decode_fixture_bytes, list_fixture_files, load_fixture_file, DEFAULT_REPLAY_STEP_MS,
};
use crate::state::ViewerState;

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("fixtures")
        .join("v1")
}

fn decode_png_rgb(png_bytes: &[u8]) -> (u32, u32, Vec<u8>) {
    let decoder = png::Decoder::new(Cursor::new(png_bytes));
    let mut reader = decoder.read_info().unwrap();
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).unwrap();
    buf.truncate(info.buffer_size());
    (info.width, info.height, buf)
}

fn write_ascii(row: &mut GridRow, start: usize, text: &str, style: CellStyle) {
    for (i, ch) in text.chars().enumerate() {
        if start + i < row.cells.len() {
            row.cells[start + i] = Cell::ascii(ch, style);
        }
    }
}

#[test]
fn all_golden_fixtures_replay_and_render_valid_deterministic_pngs() {
    let dir = fixtures_dir();
    let files = list_fixture_files(&dir).unwrap();
    assert_eq!(files.len(), 7, "expected 7 golden v1 fixtures");

    let theme = Theme::default();
    let opts = RenderOptions {
        show_dirty_rows: true,
        show_width_overlay: true,
        respect_sync_output: false,
        ..RenderOptions::default()
    };

    for path in &files {
        let mut state = load_fixture_file(path).unwrap();
        assert!(
            !state.timeline.is_empty(),
            "empty fixture {}",
            path.display()
        );
        state.seek_last();
        assert!(
            state.terminal_count() >= 1,
            "no terminal decoded from {}",
            path.display()
        );

        let mut fb1 = PixelBuffer::new(960, 540, theme.canvas_bg);
        let hit = render_viewer_frame(&state, &opts, &theme, &mut fb1);
        assert!(
            !hit.tiles.is_empty(),
            "expected >=1 rendered tile for {}",
            path.display()
        );

        let png1 = fb1.encode_png().unwrap();
        let (w, h, rgb) = decode_png_rgb(&png1);
        assert_eq!((w, h), (960, 540));
        assert_eq!(rgb.len(), (960 * 540 * 3) as usize);

        // Determinism check: second render must be byte-for-byte identical.
        let mut fb2 = PixelBuffer::new(960, 540, theme.canvas_bg);
        render_viewer_frame(&state, &opts, &theme, &mut fb2);
        assert_eq!(
            fb1.pixels(),
            fb2.pixels(),
            "non-deterministic render on {}",
            path.display()
        );
    }
}

#[test]
fn strict_viewport_and_wide_glyph_clipping_never_bleeds_outside_clip_rect() {
    let sentinel = Rgb::new(0xDE, 0xAD, 0xBE);
    let theme = Theme::default();

    // Build an 80x24 grid filled with bright truecolor text and wide CJK characters.
    let cols = 80u16;
    let rows = 24u16;
    let mut rows_data = vec![GridRow::blank(cols); usize::from(rows)];
    let bright = CellStyle {
        fg: Color::Rgb(255, 220, 40),
        bg: Color::Rgb(30, 80, 140),
        underline_color: Color::Rgb(255, 50, 90),
        attrs: CellAttrs(
            CellAttrs::BOLD
                | CellAttrs::UNDERLINE_CURLY
                | CellAttrs::STRIKETHROUGH
                | CellAttrs::OVERLINE,
        ),
        hyperlink_id: 1,
    };
    for row in &mut rows_data {
        let mut c = 0usize;
        while c + 1 < usize::from(cols) {
            row.cells[c] = Cell::wide('漢', bright);
            row.cells[c + 1] = Cell::spacer_tail(bright);
            c += 2;
        }
    }

    let snap = Message::GridSnapshot {
        terminal_ref: TerminalRef::new(42, 1),
        frame_seq: 1,
        cols,
        rows,
        screen: ScreenKind::Normal,
        cursor: CursorState {
            col: 14, // Deliberately near the right clip boundary!
            row: 3,
            visible: true,
            shape: CursorShape::Block,
            blinking: false,
        },
        modes: TerminalModes(TerminalModes::AUTO_WRAP),
        title: "clip-test".into(),
        scrollback_lines: 0,
        rows_data,
    };
    let bytes = snap
        .to_frames(0, DEFAULT_MAX_FRAME_PAYLOAD_LEN, 1)
        .unwrap()
        .into_iter()
        .flat_map(|f| f.encode_to_vec().unwrap())
        .collect::<Vec<u8>>();
    let state = ViewerState::new_replay("clip", decode_fixture_bytes(&bytes, 100).unwrap());
    let term = state.focused_buffer().unwrap();

    // Intentionally clip right through the middle of a wide CJK glyph (width = 116 px = 14.5 cols,
    // height = 70 px = 4.375 rows) inside a 260x180 sentinel-filled canvas.
    let mut fb = PixelBuffer::new(260, 180, sentinel);
    let clip = Rect::new(40, 30, 116, 70);
    let opts = RenderOptions {
        show_dirty_rows: true,
        show_width_overlay: true,
        show_cursor: true,
        ..RenderOptions::default()
    };

    render_terminal_grid(term, clip.x, clip.y, clip, &opts, &theme, true, &mut fb);

    // Every pixel outside `clip` MUST still equal `sentinel`.
    for y in 0..fb.height() {
        for x in 0..fb.width() {
            let inside = clip.contains(x as i32, y as i32);
            let px = fb.pixel_at(x, y).unwrap();
            if !inside {
                assert_eq!(px, sentinel, "clipping leak at ({x}, {y}) outside {clip:?}");
            }
        }
    }

    // Pixels inside `clip` MUST have been drawn.
    let inside_changed = (clip.y..clip.bottom())
        .flat_map(|y| (clip.x..clip.right()).map(move |x| (x as u32, y as u32)))
        .filter(|&(x, y)| fb.pixel_at(x, y).unwrap() != sentinel)
        .count();
    assert_eq!(inside_changed, (clip.w * clip.h) as usize);
}

#[test]
fn truecolor_gradient_and_256_palette_render_exact_srgb_values() {
    let state = load_fixture_file(&fixtures_dir().join("truecolor_gradient.hmx")).unwrap();
    let term = state.focused_buffer().unwrap();
    let theme = Theme::default();
    let opts = RenderOptions {
        show_cursor: false,
        show_dirty_rows: false,
        show_width_overlay: false,
        ..RenderOptions::default()
    };

    let w = u32::from(term.live.cols) * (CELL_W as u32);
    let h = u32::from(term.live.rows) * (CELL_H as u32);
    let mut fb = PixelBuffer::new(w, h, theme.canvas_bg);
    render_terminal_grid(term, 0, 0, fb.bounds(), &opts, &theme, true, &mut fb);

    // Rows 0..7 contain full block '█' with exact 24-bit Rgb(c*4, r*32, 255 - c*4).
    for r in 0..7u32 {
        for c in 0..64u32 {
            let expected = Rgb::new(
                (c * 4) as u8,
                (r * 32) as u8,
                255u8.saturating_sub((c * 4) as u8),
            );
            let px = fb
                .pixel_at(c * (CELL_W as u32) + 4, r * (CELL_H as u32) + 8)
                .unwrap();
            assert_eq!(px, expected, "truecolor mismatch at col={c}, row={r}");
        }
    }

    // Row 7 contains '~' with colored curly underline Rgb(255, 80, 120) on rows 13..=15.
    let expected_ul = Rgb::new(255, 80, 120);
    let row7_y = 7 * (CELL_H as u32);
    let ul_pixels = (0..w)
        .flat_map(|x| (13..=15u32).map(move |dy| (x, row7_y + dy)))
        .filter(|&(x, y)| fb.pixel_at(x, y).unwrap() == expected_ul)
        .count();
    assert!(
        ul_pixels >= 64 * (CELL_W as usize),
        "expected colored curly underline across all 64 cells on row 7, got {ul_pixels} px"
    );

    // Verify 256-color palette mapping (ANSI, 6x6x6 cube, grayscale ramp).
    assert_eq!(
        resolve_color(Color::Default, theme.default_fg),
        theme.default_fg
    );
    assert_eq!(indexed_color(16), Rgb::new(0, 0, 0));
    assert_eq!(indexed_color(196), Rgb::new(255, 0, 0));
    assert_eq!(indexed_color(231), Rgb::new(255, 255, 255));
    assert_eq!(indexed_color(232), Rgb::new(8, 8, 8));
    assert_eq!(indexed_color(255), Rgb::new(238, 238, 238));
}

#[test]
fn mixed_widths_cjk_spacers_wraps_and_emoji_graphemes_render_across_exact_spans() {
    let theme = Theme::default();

    // 1. Wide CJK + SpacerTail + SpacerHead + soft wrap
    let cjk_state = load_fixture_file(&fixtures_dir().join("wide_cjk_and_wraps.hmx")).unwrap();
    let cjk_term = cjk_state.focused_buffer().unwrap();
    let w = u32::from(cjk_term.live.cols) * (CELL_W as u32);
    let h = u32::from(cjk_term.live.rows) * (CELL_H as u32);

    let mut fb_plain = PixelBuffer::new(w, h, theme.canvas_bg);
    let opts_plain = RenderOptions {
        show_cursor: false,
        show_width_overlay: false,
        ..RenderOptions::default()
    };
    render_terminal_grid(
        cjk_term,
        0,
        0,
        fb_plain.bounds(),
        &opts_plain,
        &theme,
        true,
        &mut fb_plain,
    );

    // Col 0 is Wide ('日') and col 1 is SpacerTail: BOTH columns must contain non-bg pixels!
    let count_non_bg = |fb: &PixelBuffer, col: u32, row: u32| -> usize {
        let x0 = col * (CELL_W as u32);
        let y0 = row * (CELL_H as u32);
        (y0..y0 + CELL_H as u32)
            .flat_map(|y| (x0..x0 + CELL_W as u32).map(move |x| (x, y)))
            .filter(|&(x, y)| fb.pixel_at(x, y).unwrap() != theme.default_bg)
            .count()
    };
    assert!(
        count_non_bg(&fb_plain, 0, 0) > 10,
        "Wide lead col 0 should have glyph pixels"
    );
    assert!(
        count_non_bg(&fb_plain, 1, 0) > 10,
        "SpacerTail col 1 must show right half of Wide glyph"
    );

    // Distinct wide chars ('日' at col 0 vs '本' at col 2) must render distinct pixel patches.
    let extract_wide_patch = |fb: &PixelBuffer, col: u32, row: u32| -> Vec<Rgb> {
        let x0 = col * (CELL_W as u32);
        let y0 = row * (CELL_H as u32);
        (y0..y0 + CELL_H as u32)
            .flat_map(|y| (x0..x0 + 2 * CELL_W as u32).map(move |x| fb.pixel_at(x, y).unwrap()))
            .collect()
    };
    assert_ne!(
        extract_wide_patch(&fb_plain, 0, 0),
        extract_wide_patch(&fb_plain, 2, 0),
        "distinct CJK characters must render distinct reference glyphs"
    );

    // Col 14 on row 0 is SpacerHead wrap padding: blank without overlay, highlighted with width overlay!
    assert_eq!(
        cjk_term.live.rows_data[0].cells[14].width,
        CellWidth::SpacerHead
    );
    assert_eq!(count_non_bg(&fb_plain, 14, 0), 0);

    let mut fb_overlay = PixelBuffer::new(w, h, theme.canvas_bg);
    let opts_overlay = RenderOptions {
        show_cursor: false,
        show_width_overlay: true,
        ..RenderOptions::default()
    };
    render_terminal_grid(
        cjk_term,
        0,
        0,
        fb_overlay.bounds(),
        &opts_overlay,
        &theme,
        true,
        &mut fb_overlay,
    );
    assert!(
        count_non_bg(&fb_overlay, 14, 0) > 16,
        "width overlay must highlight SpacerHead at odd col 14"
    );
    // Row 2 is soft-wrapped (`WRAPPED`): right edge must show wrap marker.
    assert_eq!(
        fb_overlay.pixel_at(w - 1, 2 * (CELL_H as u32) + 4).unwrap(),
        theme.wrap_overlay
    );

    // 2. Emoji & combining grapheme clusters
    let em_state = load_fixture_file(&fixtures_dir().join("emoji_graphemes.hmx")).unwrap();
    let em_term = em_state.focused_buffer().unwrap();
    let ew = u32::from(em_term.live.cols) * (CELL_W as u32);
    let eh = u32::from(em_term.live.rows) * (CELL_H as u32);
    let mut fb_em = PixelBuffer::new(ew, eh, theme.canvas_bg);
    render_terminal_grid(
        em_term,
        0,
        0,
        fb_em.bounds(),
        &opts_plain,
        &theme,
        true,
        &mut fb_em,
    );

    // Row 0: "ZWJ: " (cols 0..5), then 👨‍👩‍👧‍👦 at cols 5..7, 🇯🇵 at cols 8..10, 👍🏽 at cols 11..13, 1️⃣ at cols 14..16.
    for lead_col in [5u32, 8, 11, 14] {
        assert!(
            count_non_bg(&fb_em, lead_col, 0) > 10,
            "wide emoji grapheme lead col {lead_col} must render"
        );
        assert!(
            count_non_bg(&fb_em, lead_col + 1, 0) > 10,
            "wide emoji grapheme SpacerTail col {} must render",
            lead_col + 1
        );
    }
    // Row 1: "Comb: " (cols 0..6), then single-width combining graphemes at cols 6, 8, 10.
    for col in [6u32, 8, 10] {
        assert!(
            count_non_bg(&fb_em, col, 1) > 8,
            "combining grapheme at col {col} must render"
        );
        // Adjacent space column must stay clean (no horizontal bleed!).
        assert_eq!(
            count_non_bg(&fb_em, col + 1, 1),
            0,
            "combining grapheme at col {col} must not bleed into col {}",
            col + 1
        );
    }
}

#[test]
fn cursor_shapes_and_dirty_row_highlight_render_distinctly() {
    let theme = Theme::default();

    // 1. Step through all 5 frames of cursor_shapes_and_modes.hmx
    let mut cur_state =
        load_fixture_file(&fixtures_dir().join("cursor_shapes_and_modes.hmx")).unwrap();
    assert_eq!(cur_state.timeline.len(), 5);

    let mut frame_buffers = Vec::new();
    for idx in 0..5 {
        cur_state.seek_to(idx);
        let term = cur_state.focused_buffer().unwrap();
        let w = u32::from(term.live.cols) * (CELL_W as u32);
        let h = u32::from(term.live.rows) * (CELL_H as u32);
        let mut fb = PixelBuffer::new(w, h, theme.canvas_bg);
        let opts = RenderOptions {
            show_cursor: true,
            cursor_blink_on: true,
            respect_sync_output: false,
            ..RenderOptions::default()
        };
        render_terminal_grid(term, 0, 0, fb.bounds(), &opts, &theme, true, &mut fb);
        frame_buffers.push(fb);
    }

    // Verify Block (frame 0) fills cell (0,1), Underline (frame 1) fills bottom rows of (4,1),
    // Bar (frame 2) fills left cols of (8,1), HollowBlock (frame 3) strokes border of (12,2),
    // Hidden (frame 4) draws no cursor at (0,3).
    assert_eq!(
        frame_buffers[0].pixel_at(4, CELL_H as u32 + 8).unwrap(),
        theme.cursor_bg
    );
    assert_eq!(
        frame_buffers[1]
            .pixel_at(4 * CELL_W as u32 + 4, CELL_H as u32 + 15)
            .unwrap(),
        theme.cursor_bg
    );
    assert_ne!(
        frame_buffers[1]
            .pixel_at(4 * CELL_W as u32 + 4, CELL_H as u32 + 2)
            .unwrap(),
        theme.cursor_bg
    );
    assert_eq!(
        frame_buffers[2]
            .pixel_at(8 * CELL_W as u32, CELL_H as u32 + 4)
            .unwrap(),
        theme.cursor_bg
    );
    assert_ne!(
        frame_buffers[2]
            .pixel_at(8 * CELL_W as u32 + 5, CELL_H as u32 + 4)
            .unwrap(),
        theme.cursor_bg
    );
    assert_eq!(
        frame_buffers[3]
            .pixel_at(12 * CELL_W as u32, 2 * CELL_H as u32)
            .unwrap(),
        theme.cursor_bg
    );
    assert_ne!(
        frame_buffers[3]
            .pixel_at(12 * CELL_W as u32 + 4, 2 * CELL_H as u32 + 8)
            .unwrap(),
        theme.cursor_bg
    );
    assert_eq!(
        frame_buffers[4].pixel_at(1, 3 * CELL_H as u32 + 8).unwrap(),
        theme.default_bg
    );

    // 2. Dirty-row highlight overlay modifies ONLY dirty row 3 in normal_screen_basic.hmx
    let mut basic = load_fixture_file(&fixtures_dir().join("normal_screen_basic.hmx")).unwrap();
    basic.seek_last();
    let term = basic.focused_buffer().unwrap();
    assert_eq!(term.live.dirty_rows, vec![3]);
    let bw = u32::from(term.live.cols) * (CELL_W as u32);
    let bh = u32::from(term.live.rows) * (CELL_H as u32);

    let mut fb_off = PixelBuffer::new(bw, bh, theme.canvas_bg);
    let mut fb_on = PixelBuffer::new(bw, bh, theme.canvas_bg);
    let opts_off = RenderOptions {
        show_dirty_rows: false,
        ..RenderOptions::default()
    };
    let opts_on = RenderOptions {
        show_dirty_rows: true,
        ..RenderOptions::default()
    };
    render_terminal_grid(
        term,
        0,
        0,
        fb_off.bounds(),
        &opts_off,
        &theme,
        true,
        &mut fb_off,
    );
    render_terminal_grid(
        term,
        0,
        0,
        fb_on.bounds(),
        &opts_on,
        &theme,
        true,
        &mut fb_on,
    );

    for r in 0..u32::from(term.live.rows) {
        let y0 = r * (CELL_H as u32);
        let row_differs = (y0..y0 + CELL_H as u32)
            .flat_map(|y| (0..bw).map(move |x| (x, y)))
            .any(|(x, y)| fb_off.pixel_at(x, y) != fb_on.pixel_at(x, y));
        if r == 3 {
            assert!(row_differs, "dirty row 3 must be highlighted");
            assert_eq!(fb_on.pixel_at(0, y0 + 4).unwrap(), theme.dirty_gutter);
        } else {
            assert!(
                !row_differs,
                "clean row {r} must not be modified by dirty overlay"
            );
        }
    }
}

#[test]
fn synchronized_output_dec_2026_prevents_partial_redraw_tearing_and_commits_atomically() {
    let tref = TerminalRef::new(9001, 1);
    let cols = 32u16;
    let rows = 4u16;
    let mut base_rows = vec![GridRow::blank(cols); usize::from(rows)];
    write_ascii(&mut base_rows[0], 0, "BASELINE ROW 0", CellStyle::default());
    write_ascii(&mut base_rows[1], 0, "BASELINE ROW 1", CellStyle::default());
    write_ascii(&mut base_rows[2], 0, "BASELINE ROW 2", CellStyle::default());

    let cursor = CursorState {
        col: 0,
        row: 0,
        visible: false,
        shape: CursorShape::Block,
        blinking: false,
    };

    let f1 = Message::GridSnapshot {
        terminal_ref: tref,
        frame_seq: 1,
        cols,
        rows,
        screen: ScreenKind::Normal,
        cursor,
        modes: TerminalModes(TerminalModes::AUTO_WRAP),
        title: "sync-test".into(),
        scrollback_lines: 0,
        rows_data: base_rows,
    };

    let mut r0_new = GridRow::blank(cols);
    write_ascii(&mut r0_new, 0, "SYNC PART 1 (ROW 0)", CellStyle::default());
    let f2 = Message::GridUpdate {
        terminal_ref: tref,
        base_seq: 1,
        frame_seq: 2,
        cols,
        rows,
        screen: ScreenKind::Normal,
        cursor,
        modes: TerminalModes(TerminalModes::AUTO_WRAP | TerminalModes::SYNCHRONIZED_OUTPUT),
        title: None,
        scrollback_lines: 0,
        dirty_rows: vec![DirtyRow {
            row_index: 0,
            row: r0_new,
        }],
    };

    let mut r1_new = GridRow::blank(cols);
    write_ascii(&mut r1_new, 0, "SYNC PART 2 (ROW 1)", CellStyle::default());
    let f3 = Message::GridUpdate {
        terminal_ref: tref,
        base_seq: 2,
        frame_seq: 3,
        cols,
        rows,
        screen: ScreenKind::Normal,
        cursor,
        modes: TerminalModes(TerminalModes::AUTO_WRAP | TerminalModes::SYNCHRONIZED_OUTPUT),
        title: None,
        scrollback_lines: 0,
        dirty_rows: vec![DirtyRow {
            row_index: 1,
            row: r1_new,
        }],
    };

    let mut r2_new = GridRow::blank(cols);
    write_ascii(&mut r2_new, 0, "SYNC COMMIT (ROW 2)", CellStyle::default());
    let f4 = Message::GridUpdate {
        terminal_ref: tref,
        base_seq: 3,
        frame_seq: 4,
        cols,
        rows,
        screen: ScreenKind::Normal,
        cursor,
        modes: TerminalModes(TerminalModes::AUTO_WRAP), // DEC 2026 OFF -> atomic commit!
        title: None,
        scrollback_lines: 0,
        dirty_rows: vec![DirtyRow {
            row_index: 2,
            row: r2_new,
        }],
    };

    let mut stream_bytes = Vec::new();
    for (idx, msg) in [f1, f2, f3, f4].iter().enumerate() {
        for frame in msg
            .to_frames(0, DEFAULT_MAX_FRAME_PAYLOAD_LEN, (idx + 1) as u32)
            .unwrap()
        {
            stream_bytes.extend_from_slice(&frame.encode_to_vec().unwrap());
        }
    }

    let entries = decode_fixture_bytes(&stream_bytes, DEFAULT_REPLAY_STEP_MS).unwrap();
    let mut state = ViewerState::new_replay("sync-test", entries);
    let theme = Theme::default();
    let w = u32::from(cols) * (CELL_W as u32);
    let h = u32::from(rows) * (CELL_H as u32);

    let render_grid = |st: &ViewerState, respect_sync: bool| -> PixelBuffer {
        let mut fb = PixelBuffer::new(w, h, theme.canvas_bg);
        let opts = RenderOptions {
            respect_sync_output: respect_sync,
            show_dirty_rows: false,
            show_cursor: false,
            ..RenderOptions::default()
        };
        render_terminal_grid(
            st.focused_buffer().unwrap(),
            0,
            0,
            fb.bounds(),
            &opts,
            &theme,
            true,
            &mut fb,
        );
        fb
    };

    // Frame 1 (index 0): baseline committed
    state.seek_to(0);
    let fb_f1 = render_grid(&state, true);
    assert!(!state.focused_buffer().unwrap().sync_pending);

    // Frame 2 (index 1): SYNC ON -> presented output MUST remain identical to Frame 1 (no tearing!)
    state.seek_to(1);
    let fb_f2_gated = render_grid(&state, true);
    let fb_f2_raw = render_grid(&state, false);
    assert!(state.focused_buffer().unwrap().sync_pending);
    assert_eq!(state.focused_buffer().unwrap().sync_buffered_frames, 1);
    assert_eq!(
        fb_f2_gated.pixels(),
        fb_f1.pixels(),
        "DEC 2026 sync gate must hold prior committed frame during partial update 1"
    );
    assert_ne!(
        fb_f2_raw.pixels(),
        fb_f1.pixels(),
        "inspector sync bypass must reveal buffered intermediate frame"
    );

    // Frame 3 (index 2): still SYNC ON -> presented output STILL identical to Frame 1
    state.seek_to(2);
    let fb_f3_gated = render_grid(&state, true);
    assert_eq!(state.focused_buffer().unwrap().sync_buffered_frames, 2);
    assert_eq!(
        fb_f3_gated.pixels(),
        fb_f1.pixels(),
        "DEC 2026 sync gate must hold prior committed frame during partial update 2"
    );

    // Frame 4 (index 3): SYNC OFF -> all 3 dirty rows commit atomically!
    state.seek_to(3);
    let term4 = state.focused_buffer().unwrap();
    assert!(!term4.sync_pending);
    assert_eq!(term4.sync_buffered_frames, 0);
    assert_eq!(term4.live.dirty_rows, vec![0, 1, 2]);
    let fb_f4 = render_grid(&state, true);
    assert_ne!(fb_f4.pixels(), fb_f1.pixels());
    assert_eq!(fb_f4.pixels(), render_grid(&state, false).pixels());
}

#[test]
fn interleaved_multi_terminal_fragmentation_events_and_hit_testing() {
    let mut state =
        load_fixture_file(&fixtures_dir().join("interleaved_streams_and_fragmentation.hmx"))
            .unwrap();
    state.seek_last();

    // Both terminals must be present and track exact fragmented wire metadata + 6 ordered events.
    assert_eq!(state.terminal_count(), 2);
    let terms = state.ordered_terminals();
    let term_a = terms
        .iter()
        .find(|t| t.terminal_ref == TerminalRef::new(0xA001, 1))
        .unwrap();
    let term_b = terms
        .iter()
        .find(|t| t.terminal_ref == TerminalRef::new(0xB002, 3))
        .unwrap();

    assert!(term_a.last_was_fragmented);
    assert!(term_a.last_wire_frames >= 3);
    assert_eq!(term_a.total_events_received, 6);
    assert_eq!(
        term_a.resolve_hyperlink(1),
        Some("https://github.com/shllai/hexomux")
    );
    assert_eq!(term_b.live.frame_seq, 2);

    // Render multi-terminal tiled view and verify both tiles are non-overlapping and hit-testable.
    let theme = Theme::default();
    let opts = RenderOptions {
        multi_view: true,
        show_inspector: true,
        ..RenderOptions::default()
    };
    let mut fb = PixelBuffer::new(1280, 720, theme.canvas_bg);
    let hit = render_viewer_frame(&state, &opts, &theme, &mut fb);
    assert_eq!(hit.tiles.len(), 2);
    assert!(
        hit.tiles[0]
            .tile_rect
            .intersect(hit.tiles[1].tile_rect)
            .is_empty(),
        "multi-terminal tiles must never overlap"
    );

    // Verify cell hit-testing maps pixel coordinates back to exact (col, row).
    let t0 = hit.tiles[0];
    let cell = t0.pixel_to_cell(t0.origin_x + 2 * t0.cell_w + 1, t0.origin_y + t0.cell_h + 1);
    assert_eq!(cell, Some((2, 1)));

    // Step backward and forward deterministically.
    let end_idx = state.cursor_index;
    assert!(state.step_backward());
    assert_eq!(state.cursor_index, end_idx - 1);
    assert!(state.step_forward());
    assert_eq!(state.cursor_index, end_idx);
}

#[test]
fn live_viewer_connects_to_mock_server_streams_multi_terminal_and_renders_png() {
    let tmp = std::env::temp_dir().join(format!(
        "hexomux-viewer-live-test-{}.sock",
        std::process::id()
    ));
    let mut srv_cfg = MockServerConfig::new(&tmp);
    srv_cfg.initial_terminals = 16;
    srv_cfg.fps = 30;
    srv_cfg.cols = 60;
    srv_cfg.rows = 16;
    let server = MockServer::start(srv_cfg).unwrap();

    let live_cfg = LiveClientConfig::new(server.socket_path());
    let (mut client, mut state) = LiveClient::connect(&live_cfg).unwrap();
    assert_eq!(client.initial_terminals.len(), 16);

    // Wait until all 16 terminals deliver initial snapshots plus live dirty updates.
    let deadline = Instant::now() + Duration::from_secs(5);
    while (state.terminal_count() < 16 || state.timeline.len() < 24) && Instant::now() < deadline {
        client.wait_into(&mut state, true, Duration::from_millis(40));
    }
    assert_eq!(state.terminal_count(), 16);
    assert!(state.timeline.len() >= 24);

    // Exercise live interactive input forwarding to focused terminal.
    let focused = state.focused_buffer().unwrap().terminal_ref;
    client.send_input_text(focused, "viewer-live").unwrap();
    client
        .send_input_key(
            focused,
            KeyCode::Enter,
            Modifiers::NONE,
            KeyEventKind::Press,
        )
        .unwrap();

    // Render live 16-terminal tiled view and verify valid PNG output.
    let theme = Theme::default();
    let opts = RenderOptions {
        multi_view: true,
        show_dirty_rows: true,
        show_inspector: true,
        playing: true,
        ..RenderOptions::default()
    };
    let mut fb = PixelBuffer::new(1280, 760, theme.canvas_bg);
    let hit = render_viewer_frame(&state, &opts, &theme, &mut fb);
    assert_eq!(hit.tiles.len(), 16);

    let png = fb.encode_png().unwrap();
    let (w, h, _) = decode_png_rgb(&png);
    assert_eq!((w, h), (1280, 760));

    drop(client);
    server.shutdown();
}

#[cfg(feature = "gpu")]
mod gpu_tests {
    use super::*;
    use crate::gpu::{compare_pixel_buffers, GpuBackendConfig, GpuRenderer};
    use crate::renderer::{render_tiled_grids_only, MAX_TILES_PER_PAGE};

    #[test]
    fn gpu_matches_software_reference_bit_for_bit_across_all_golden_fixtures() {
        let dir = fixtures_dir();
        let files = list_fixture_files(&dir).unwrap();
        assert_eq!(files.len(), 7);

        let theme = Theme::default();
        let opts = RenderOptions {
            show_dirty_rows: false,
            show_width_overlay: false,
            show_inspector: true,
            multi_view: true,
            ..RenderOptions::default()
        };
        let mut gpu = GpuRenderer::new(GpuBackendConfig {
            width: 1180,
            height: 720,
            dirty_batching: true,
            ..GpuBackendConfig::default()
        })
        .unwrap();
        let mut sw_fb = PixelBuffer::new(1180, 720, theme.canvas_bg);

        for file in &files {
            let mut state = load_fixture_file(file).unwrap();
            // Replay every timeline entry incrementally to verify BOTH initial full draws
            // and incremental dirty-row batching match HV1 bit-for-bit!
            state.seek_first();
            gpu.invalidate();
            loop {
                render_viewer_frame(&state, &opts, &theme, &mut sw_fb);
                let (_hit, _stats) = gpu
                    .render_viewer_frame(&state, &opts, &theme, MAX_TILES_PER_PAGE)
                    .unwrap();
                let gpu_fb = gpu.readback_to_pixel_buffer().unwrap();
                let diff = compare_pixel_buffers(&sw_fb, &gpu_fb);
                assert_eq!(
                    diff.differing_pixels,
                    0,
                    "visual diff on {} frame {}: {:?} (max_d={})",
                    file.display(),
                    state.cursor_index,
                    diff.first_diff,
                    diff.max_channel_delta
                );
                if !state.step_forward() {
                    break;
                }
            }
        }
        assert!(gpu.atlas_glyph_count() > 60);
    }

    #[test]
    fn gpu_strict_viewport_clipping_and_wide_glyphs_match_software_reference() {
        let theme = Theme::default();
        let mut state = load_fixture_file(&fixtures_dir().join("wide_cjk_and_wraps.hmx")).unwrap();
        state.seek_last();
        let term = state.focused_buffer().unwrap();

        let opts = RenderOptions {
            scale: 1,
            show_dirty_rows: false,
            show_width_overlay: false,
            ..RenderOptions::default()
        };
        let clip = Rect::new(20, 14, 93, 47); // deliberately slices mid-glyph horizontally & vertically
        let sentinel = Rgb::new(0x12, 0x34, 0x56);

        let mut sw_fb = PixelBuffer::new(220, 120, sentinel);
        render_terminal_grid(term, 15, 10, clip, &opts, &theme, true, &mut sw_fb);

        let mut gpu = GpuRenderer::new(GpuBackendConfig {
            width: 220,
            height: 120,
            ..GpuBackendConfig::default()
        })
        .unwrap();
        gpu.render_grid_presentation(
            term.presented(true),
            15,
            10,
            clip,
            &opts,
            &theme,
            true,
            sentinel,
        )
        .unwrap();
        let gpu_fb = gpu.readback_to_pixel_buffer().unwrap();

        let diff = compare_pixel_buffers(&sw_fb, &gpu_fb);
        assert_eq!(
            diff.differing_pixels, 0,
            "strict clip diff: {:?}",
            diff.first_diff
        );
        // Verify sentinel outside clip is completely untouched on GPU too.
        for y in 0..120u32 {
            for x in 0..220u32 {
                if !clip.contains(x as i32, y as i32) {
                    assert_eq!(gpu_fb.pixel_at(x, y).unwrap(), sentinel);
                }
            }
        }
    }

    #[test]
    fn gpu_context_loss_and_recovery_restores_zero_diff_output() {
        let theme = Theme::default();
        let opts = RenderOptions::default();
        let mut state = load_fixture_file(&fixtures_dir().join("truecolor_gradient.hmx")).unwrap();
        state.seek_last();

        let mut sw_fb = PixelBuffer::new(1024, 600, theme.canvas_bg);
        render_viewer_frame(&state, &opts, &theme, &mut sw_fb);

        let mut gpu = GpuRenderer::new(GpuBackendConfig {
            width: 1024,
            height: 600,
            dirty_batching: true,
            ..GpuBackendConfig::default()
        })
        .unwrap();
        gpu.render_viewer_frame(&state, &opts, &theme, MAX_TILES_PER_PAGE)
            .unwrap();
        let pre_fb = gpu.readback_to_pixel_buffer().unwrap();
        assert_eq!(compare_pixel_buffers(&sw_fb, &pre_fb).differing_pixels, 0);

        // Simulate catastrophic GPU context loss (VK_ERROR_DEVICE_LOST / driver reset).
        gpu.simulate_context_loss();
        assert!(gpu.is_context_lost());
        assert!(gpu
            .render_viewer_frame(&state, &opts, &theme, MAX_TILES_PER_PAGE)
            .is_err());

        // Recover GPU device, pipelines, shared glyph atlas, and retained compositing target.
        let recovery_time = gpu.recover().unwrap();
        assert!(!gpu.is_context_lost());
        assert!(recovery_time < Duration::from_secs(5));

        let (_hit, stats) = gpu
            .render_viewer_frame(&state, &opts, &theme, MAX_TILES_PER_PAGE)
            .unwrap();
        assert!(stats.full_redraw);
        assert!(stats.atlas_glyph_count > 40);

        let post_fb = gpu.readback_to_pixel_buffer().unwrap();
        let diff = compare_pixel_buffers(&sw_fb, &post_fb);
        assert_eq!(
            diff.differing_pixels, 0,
            "post-recovery visual diff: {:?}",
            diff.first_diff
        );
    }

    #[test]
    fn gpu_live_16_terminals_input_resize_and_reconnect_over_wire_v1() {
        let tmp = std::env::temp_dir().join(format!(
            "hexomux-gpu-live-16-test-{}.sock",
            std::process::id()
        ));
        let make_srv = |path: &std::path::PathBuf| {
            let mut srv_cfg = MockServerConfig::new(path);
            srv_cfg.initial_terminals = 16;
            srv_cfg.fps = 30;
            srv_cfg.cols = 80;
            srv_cfg.rows = 24;
            MockServer::start(srv_cfg).unwrap()
        };
        let server = make_srv(&tmp);

        let live_cfg = LiveClientConfig::new(server.socket_path());
        let (mut client, mut state) = LiveClient::connect(&live_cfg).unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while state.terminal_count() < 16 && Instant::now() < deadline {
            client.wait_into(&mut state, true, Duration::from_millis(30));
        }
        assert_eq!(state.terminal_count(), 16);

        let theme = Theme::default();
        let opts = RenderOptions {
            show_dirty_rows: false,
            show_width_overlay: false,
            show_inspector: false,
            multi_view: true,
            playing: true,
            ..RenderOptions::default()
        };
        let mut gpu = GpuRenderer::new(GpuBackendConfig {
            width: 1280,
            height: 760,
            dirty_batching: true,
            ..GpuBackendConfig::default()
        })
        .unwrap();
        let mut sw_fb = PixelBuffer::new(1280, 760, theme.canvas_bg);

        // 1. Initial full GPU render of 16 live tiled grids
        {
            let terms = state.ordered_terminals();
            let (_hits, stats0) = gpu
                .render_tiled_grids_only(&terms, state.focused_terminal, &opts, &theme)
                .unwrap();
            assert!(stats0.full_redraw);
            render_tiled_grids_only(&terms, state.focused_terminal, &opts, &theme, &mut sw_fb);
            let gpu_fb = gpu.readback_to_pixel_buffer().unwrap();
            assert_eq!(compare_pixel_buffers(&sw_fb, &gpu_fb).differing_pixels, 0);
        }

        // 2. Live interactive INPUT over Wire Protocol v1 + incremental dirty-row GPU batch
        let focused = state.focused_buffer().unwrap().terminal_ref;
        client.send_input_text(focused, "gpu-ping").unwrap();
        let wait_input = Instant::now() + Duration::from_secs(3);
        let mut saw_echo = false;
        while Instant::now() < wait_input {
            client.wait_into(&mut state, true, Duration::from_millis(25));
            let terms = state.ordered_terminals();
            let (_hits, stats) = gpu
                .render_tiled_grids_only(&terms, state.focused_terminal, &opts, &theme)
                .unwrap();
            assert!(!stats.full_redraw);
            // Check row 2 of focused terminal for "gpu-ping" echo
            if let Some(buf) = state.focused_buffer() {
                let row2: String = buf.live.rows_data[2]
                    .cells
                    .iter()
                    .filter_map(|c| match c.content {
                        hexomux_proto::CellContent::Char(ch) => Some(ch),
                        _ => None,
                    })
                    .collect();
                if row2.contains("gpu-ping") {
                    saw_echo = true;
                    break;
                }
            }
        }
        assert!(saw_echo, "did not observe live input echo over Wire v1");
        {
            let terms = state.ordered_terminals();
            render_tiled_grids_only(&terms, state.focused_terminal, &opts, &theme, &mut sw_fb);
            let gpu_fb = gpu.readback_to_pixel_buffer().unwrap();
            let diff = compare_pixel_buffers(&sw_fb, &gpu_fb);
            assert_eq!(
                diff.differing_pixels, 0,
                "incremental dirty-row GPU diff after live input: {:?}",
                diff.first_diff
            );
        }

        // 3. Live RESIZE over Wire Protocol v1 (80x24 -> 96x28)
        client.send_resize(focused, 96, 28).unwrap();
        let wait_resize = Instant::now() + Duration::from_secs(3);
        let mut saw_resize = false;
        while Instant::now() < wait_resize {
            client.wait_into(&mut state, true, Duration::from_millis(25));
            if let Some(buf) = state.focused_buffer() {
                if buf.live.cols == 96 && buf.live.rows == 28 {
                    saw_resize = true;
                    break;
                }
            }
        }
        assert!(saw_resize, "did not observe live RESIZE snapshot");
        {
            let terms = state.ordered_terminals();
            gpu.render_tiled_grids_only(&terms, state.focused_terminal, &opts, &theme)
                .unwrap();
            render_tiled_grids_only(&terms, state.focused_terminal, &opts, &theme, &mut sw_fb);
            let gpu_fb = gpu.readback_to_pixel_buffer().unwrap();
            assert_eq!(compare_pixel_buffers(&sw_fb, &gpu_fb).differing_pixels, 0);
        }

        // 4. Live RECONNECT after server restart on the same UDS path
        server.shutdown();
        let server2 = make_srv(&tmp);
        client.reconnect(&mut state).unwrap();
        let wait_reconn = Instant::now() + Duration::from_secs(3);
        let before_msgs = state.total_messages_seen;
        while state.total_messages_seen < before_msgs + 16 && Instant::now() < wait_reconn {
            client.wait_into(&mut state, true, Duration::from_millis(25));
        }
        assert!(state.total_messages_seen >= before_msgs + 16);
        {
            let terms = state.ordered_terminals();
            gpu.render_tiled_grids_only(&terms, state.focused_terminal, &opts, &theme)
                .unwrap();
            render_tiled_grids_only(&terms, state.focused_terminal, &opts, &theme, &mut sw_fb);
            let gpu_fb = gpu.readback_to_pixel_buffer().unwrap();
            assert_eq!(compare_pixel_buffers(&sw_fb, &gpu_fb).differing_pixels, 0);
        }

        drop(client);
        server2.shutdown();
    }
}
