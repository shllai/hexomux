use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use hexomux_proto::{
    Capabilities, Cell, CellAttrs, CellContent, CellStyle, CellWidth, ClipboardTarget, Color,
    CursorShape, CursorState, DirtyRow, FragmentReassembler, Frame, GridRow, LifecycleEvent,
    Message, MouseTrackingMode, ProgressState, ProtocolError, RowFlags, ScreenKind, SubscribeFlags,
    SubscriptionPriority, TerminalDetails, TerminalEvent, TerminalInfo, TerminalModes, TerminalRef,
    TerminalState, DEFAULT_MAX_FRAME_PAYLOAD_LEN, MAX_PASTE_LEN, PROTOCOL_VERSION_V1,
};

use crate::synthetic::{write_grapheme_to_row, write_text_to_row};

/// A deterministic golden wire fixture in `.hmx` binary stream format.
#[derive(Debug, Clone)]
pub struct FixtureSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub bytes: Vec<u8>,
    pub wire_frame_count: usize,
    pub logical_message_count: usize,
}

/// Decoded summary produced by [`verify_fixture_bytes`].
#[derive(Debug, Clone)]
pub struct FixtureSummary {
    pub wire_frame_count: usize,
    pub logical_message_count: usize,
    pub snapshots: usize,
    pub updates: usize,
    pub events: usize,
    pub fragmented_frames: usize,
    pub terminal_refs_seen: usize,
}

fn push_msg_frames(
    out: &mut Vec<u8>,
    frame_count: &mut usize,
    msg_count: &mut usize,
    request_id: u32,
    msg: &Message,
    max_frame_payload: u32,
    stream_id: u32,
) -> Result<(), ProtocolError> {
    let frames = msg.to_frames(request_id, max_frame_payload, stream_id)?;
    for f in frames {
        out.extend_from_slice(&f.encode_to_vec()?);
        *frame_count += 1;
    }
    *msg_count += 1;
    Ok(())
}

fn handshake_messages() -> (Message, Message) {
    let hello = Message::Hello {
        client_min_version: PROTOCOL_VERSION_V1,
        client_max_version: PROTOCOL_VERSION_V1,
        capabilities: Capabilities::V1_BASE,
        max_frame_payload_len: DEFAULT_MAX_FRAME_PAYLOAD_LEN,
        client_name: "hexomux-golden-fixture".into(),
    };
    let welcome = Message::Welcome {
        negotiated_version: PROTOCOL_VERSION_V1,
        server_capabilities: Capabilities::V1_BASE,
        negotiated_capabilities: Capabilities::V1_BASE,
        max_frame_payload_len: DEFAULT_MAX_FRAME_PAYLOAD_LEN,
        max_paste_len: MAX_PASTE_LEN as u32,
        server_name: "hexomux-mock-v1".into(),
        server_instance_id: 0x0001_0002_0003_0004,
    };
    (hello, welcome)
}

fn build_normal_screen_basic() -> Result<FixtureSpec, ProtocolError> {
    let mut bytes = Vec::new();
    let mut wire_frames = 0;
    let mut logical_msgs = 0;
    let tref = TerminalRef::new(1001, 1);

    let (hello, welcome) = handshake_messages();
    push_msg_frames(
        &mut bytes,
        &mut wire_frames,
        &mut logical_msgs,
        1,
        &hello,
        DEFAULT_MAX_FRAME_PAYLOAD_LEN,
        1,
    )?;
    push_msg_frames(
        &mut bytes,
        &mut wire_frames,
        &mut logical_msgs,
        1,
        &welcome,
        DEFAULT_MAX_FRAME_PAYLOAD_LEN,
        2,
    )?;

    let cols = 40;
    let rows = 6;
    let mut grid = vec![GridRow::blank(cols); usize::from(rows)];

    let bold_green = CellStyle {
        fg: Color::Indexed(10),
        attrs: CellAttrs(CellAttrs::BOLD),
        ..CellStyle::default()
    };
    let italic_cyan = CellStyle {
        fg: Color::Indexed(14),
        attrs: CellAttrs(CellAttrs::ITALIC | CellAttrs::UNDERLINE_SINGLE),
        ..CellStyle::default()
    };
    let inv_strike = CellStyle {
        fg: Color::Indexed(15),
        bg: Color::Indexed(238),
        attrs: CellAttrs(CellAttrs::INVERSE | CellAttrs::STRIKETHROUGH),
        ..CellStyle::default()
    };

    write_text_to_row(&mut grid[0], 0, "$ ls -la /hexomux", bold_green);
    write_text_to_row(&mut grid[1], 0, "Cargo.toml  README.md  docs/", italic_cyan);
    write_text_to_row(&mut grid[2], 0, "status: NORMAL SCREEN (SGR)", inv_strike);

    let snap = Message::GridSnapshot {
        terminal_ref: tref,
        frame_seq: 1,
        cols,
        rows,
        screen: ScreenKind::Normal,
        cursor: CursorState {
            col: 17,
            row: 0,
            visible: true,
            shape: CursorShape::Block,
            blinking: true,
        },
        modes: TerminalModes(TerminalModes::AUTO_WRAP | TerminalModes::BRACKETED_PASTE),
        title: "normal-screen".into(),
        scrollback_lines: 120,
        rows_data: grid,
    };
    push_msg_frames(
        &mut bytes,
        &mut wire_frames,
        &mut logical_msgs,
        0,
        &snap,
        DEFAULT_MAX_FRAME_PAYLOAD_LEN,
        3,
    )?;

    let mut dirty_row = GridRow::blank(cols);
    write_text_to_row(&mut dirty_row, 0, "$ echo ok -> 0", bold_green);
    let update = Message::GridUpdate {
        terminal_ref: tref,
        base_seq: 1,
        frame_seq: 2,
        cols,
        rows,
        screen: ScreenKind::Normal,
        cursor: CursorState {
            col: 14,
            row: 3,
            visible: true,
            shape: CursorShape::Block,
            blinking: true,
        },
        modes: TerminalModes(TerminalModes::AUTO_WRAP | TerminalModes::BRACKETED_PASTE),
        title: None,
        scrollback_lines: 121,
        dirty_rows: vec![DirtyRow {
            row_index: 3,
            row: dirty_row,
        }],
    };
    push_msg_frames(
        &mut bytes,
        &mut wire_frames,
        &mut logical_msgs,
        0,
        &update,
        DEFAULT_MAX_FRAME_PAYLOAD_LEN,
        4,
    )?;

    Ok(FixtureSpec {
        name: "normal_screen_basic.hmx",
        description: "Handshake + normal screen snapshot + dirty-row update with ANSI/256 colors and SGR styles",
        bytes,
        wire_frame_count: wire_frames,
        logical_message_count: logical_msgs,
    })
}

fn build_alternate_screen_switch() -> Result<FixtureSpec, ProtocolError> {
    let mut bytes = Vec::new();
    let mut wire_frames = 0;
    let mut logical_msgs = 0;
    let tref = TerminalRef::new(1002, 1);
    let cols = 48;
    let rows = 8;

    let mut normal_rows = vec![GridRow::blank(cols); usize::from(rows)];
    write_text_to_row(
        &mut normal_rows[0],
        0,
        "$ hx src/main.rs",
        CellStyle::default(),
    );
    let snap_normal = Message::GridSnapshot {
        terminal_ref: tref,
        frame_seq: 1,
        cols,
        rows,
        screen: ScreenKind::Normal,
        cursor: CursorState {
            col: 16,
            row: 0,
            visible: true,
            shape: CursorShape::Block,
            blinking: true,
        },
        modes: TerminalModes(TerminalModes::AUTO_WRAP),
        title: "shell".into(),
        scrollback_lines: 40,
        rows_data: normal_rows.clone(),
    };
    push_msg_frames(
        &mut bytes,
        &mut wire_frames,
        &mut logical_msgs,
        0,
        &snap_normal,
        DEFAULT_MAX_FRAME_PAYLOAD_LEN,
        1,
    )?;

    // Switch to Alternate Screen (full atomic SNAPSHOT)
    let mut alt_rows = vec![GridRow::blank(cols); usize::from(rows)];
    let status_style = CellStyle {
        fg: Color::Rgb(15, 20, 28),
        bg: Color::Rgb(130, 190, 255),
        attrs: CellAttrs(CellAttrs::BOLD),
        ..CellStyle::default()
    };
    for c in &mut alt_rows[7].cells {
        c.style = status_style;
    }
    write_text_to_row(&mut alt_rows[0], 0, "1 | fn main() {", CellStyle::default());
    write_text_to_row(
        &mut alt_rows[1],
        0,
        "2 |     println!(\"alt screen\");",
        CellStyle::default(),
    );
    write_text_to_row(&mut alt_rows[2], 0, "3 | }", CellStyle::default());
    write_text_to_row(
        &mut alt_rows[7],
        0,
        " NORMAL  src/main.rs  UTF-8  1:1 ",
        status_style,
    );

    let alt_modes = TerminalModes(
        TerminalModes::ALT_SCREEN
            | TerminalModes::APPLICATION_CURSOR_KEYS
            | TerminalModes::MOUSE_SGR_EXT
            | TerminalModes::SYNCHRONIZED_OUTPUT,
    );
    let snap_alt = Message::GridSnapshot {
        terminal_ref: tref,
        frame_seq: 2,
        cols,
        rows,
        screen: ScreenKind::Alternate,
        cursor: CursorState {
            col: 4,
            row: 0,
            visible: true,
            shape: CursorShape::Bar,
            blinking: false,
        },
        modes: alt_modes,
        title: "hx - src/main.rs".into(),
        scrollback_lines: 0,
        rows_data: alt_rows,
    };
    push_msg_frames(
        &mut bytes,
        &mut wire_frames,
        &mut logical_msgs,
        0,
        &snap_alt,
        DEFAULT_MAX_FRAME_PAYLOAD_LEN,
        2,
    )?;

    // Dirty update inside Alternate Screen
    let mut edited_row = GridRow::blank(cols);
    write_text_to_row(
        &mut edited_row,
        0,
        "2 |     println!(\"alt updated\");",
        CellStyle::default(),
    );
    let alt_update = Message::GridUpdate {
        terminal_ref: tref,
        base_seq: 2,
        frame_seq: 3,
        cols,
        rows,
        screen: ScreenKind::Alternate,
        cursor: CursorState {
            col: 28,
            row: 1,
            visible: true,
            shape: CursorShape::Bar,
            blinking: false,
        },
        modes: alt_modes,
        title: None,
        scrollback_lines: 0,
        dirty_rows: vec![DirtyRow {
            row_index: 1,
            row: edited_row,
        }],
    };
    push_msg_frames(
        &mut bytes,
        &mut wire_frames,
        &mut logical_msgs,
        0,
        &alt_update,
        DEFAULT_MAX_FRAME_PAYLOAD_LEN,
        3,
    )?;

    // Return to Normal Screen
    let snap_back = Message::GridSnapshot {
        terminal_ref: tref,
        frame_seq: 4,
        cols,
        rows,
        screen: ScreenKind::Normal,
        cursor: CursorState {
            col: 0,
            row: 1,
            visible: true,
            shape: CursorShape::Block,
            blinking: true,
        },
        modes: TerminalModes(TerminalModes::AUTO_WRAP),
        title: "shell".into(),
        scrollback_lines: 40,
        rows_data: normal_rows,
    };
    push_msg_frames(
        &mut bytes,
        &mut wire_frames,
        &mut logical_msgs,
        0,
        &snap_back,
        DEFAULT_MAX_FRAME_PAYLOAD_LEN,
        4,
    )?;

    Ok(FixtureSpec {
        name: "alternate_screen_switch.hmx",
        description: "Normal -> Alternate screen switch, alt-screen dirty update, and return to Normal screen",
        bytes,
        wire_frame_count: wire_frames,
        logical_message_count: logical_msgs,
    })
}

fn build_truecolor_gradient() -> Result<FixtureSpec, ProtocolError> {
    let mut bytes = Vec::new();
    let mut wire_frames = 0;
    let mut logical_msgs = 0;
    let tref = TerminalRef::new(1003, 1);
    let cols = 64u16;
    let rows = 8u16;
    let mut grid = Vec::with_capacity(usize::from(rows));

    for r in 0..usize::from(rows) {
        let mut row = GridRow::blank(cols);
        for (c, cell) in row.cells.iter_mut().enumerate() {
            let red = (c * 4) as u8;
            let green = (r * 32) as u8;
            let blue = 255u8.saturating_sub(red);
            let ul_color = if r == 7 {
                Color::Rgb(255, 80, 120)
            } else {
                Color::Default
            };
            let attrs = if r == 7 {
                CellAttrs(CellAttrs::UNDERLINE_CURLY | CellAttrs::BOLD)
            } else {
                CellAttrs::NONE
            };
            *cell = Cell::ascii(
                if r == 7 { '~' } else { '█' },
                CellStyle {
                    fg: Color::Rgb(red, green, blue),
                    bg: Color::Rgb(red / 3, green / 3, blue / 3),
                    underline_color: ul_color,
                    attrs,
                    hyperlink_id: 0,
                },
            );
        }
        grid.push(row);
    }

    let snap = Message::GridSnapshot {
        terminal_ref: tref,
        frame_seq: 1,
        cols,
        rows,
        screen: ScreenKind::Normal,
        cursor: CursorState {
            col: 0,
            row: 0,
            visible: false,
            shape: CursorShape::Block,
            blinking: false,
        },
        modes: TerminalModes(TerminalModes::AUTO_WRAP),
        title: "truecolor-gradient".into(),
        scrollback_lines: 0,
        rows_data: grid,
    };
    push_msg_frames(
        &mut bytes,
        &mut wire_frames,
        &mut logical_msgs,
        0,
        &snap,
        DEFAULT_MAX_FRAME_PAYLOAD_LEN,
        1,
    )?;

    Ok(FixtureSpec {
        name: "truecolor_gradient.hmx",
        description: "24-bit RGB foreground, background, and colored curly underline gradient grid",
        bytes,
        wire_frame_count: wire_frames,
        logical_message_count: logical_msgs,
    })
}

fn build_wide_cjk_and_wraps() -> Result<FixtureSpec, ProtocolError> {
    let mut bytes = Vec::new();
    let mut wire_frames = 0;
    let mut logical_msgs = 0;
    let tref = TerminalRef::new(1004, 1);
    let cols = 15u16; // Odd column width intentionally triggers SpacerHead wrap padding!
    let rows = 5u16;
    let mut grid = vec![GridRow::blank(cols); usize::from(rows)];

    let style = CellStyle {
        fg: Color::Indexed(223),
        ..CellStyle::default()
    };

    // Row 0: 14 cols of wide CJK ("日本語漢字한글") + col 14 SpacerHead wrap padding!
    let end_col = write_text_to_row(&mut grid[0], 0, "日本語漢字한글中", style);
    assert_eq!(end_col, 15);
    assert!(grid[0].flags.is_wrapped());
    assert_eq!(grid[0].cells[14].width, CellWidth::SpacerHead);

    // Row 1: Continuation of wrapped CJK line
    write_text_to_row(&mut grid[1], 0, "中文テスト完了", style);

    // Row 2 -> Row 3: Soft-wrapped ASCII line
    write_text_to_row(&mut grid[2], 0, "abcdefghijklmno", CellStyle::default());
    grid[2].flags.0 |= RowFlags::WRAPPED;
    write_text_to_row(&mut grid[3], 0, "pqrstuvwxyz", CellStyle::default());

    let snap = Message::GridSnapshot {
        terminal_ref: tref,
        frame_seq: 1,
        cols,
        rows,
        screen: ScreenKind::Normal,
        cursor: CursorState {
            col: 11,
            row: 3,
            visible: true,
            shape: CursorShape::Underline,
            blinking: false,
        },
        modes: TerminalModes(TerminalModes::AUTO_WRAP),
        title: "wide-cjk-wraps".into(),
        scrollback_lines: 0,
        rows_data: grid,
    };
    push_msg_frames(
        &mut bytes,
        &mut wire_frames,
        &mut logical_msgs,
        0,
        &snap,
        DEFAULT_MAX_FRAME_PAYLOAD_LEN,
        1,
    )?;

    Ok(FixtureSpec {
        name: "wide_cjk_and_wraps.hmx",
        description:
            "Wide CJK (Wide + SpacerTail), end-of-row SpacerHead padding, and soft-wrapped rows",
        bytes,
        wire_frame_count: wire_frames,
        logical_message_count: logical_msgs,
    })
}

fn build_emoji_graphemes() -> Result<FixtureSpec, ProtocolError> {
    let mut bytes = Vec::new();
    let mut wire_frames = 0;
    let mut logical_msgs = 0;
    let tref = TerminalRef::new(1005, 1);
    let cols = 32u16;
    let rows = 4u16;
    let mut grid = vec![GridRow::blank(cols); usize::from(rows)];

    let st = CellStyle {
        fg: Color::Rgb(245, 245, 250),
        ..CellStyle::default()
    };

    // Row 0: ZWJ family, regional flag, skin tone modifier, keycap
    let mut c = write_text_to_row(&mut grid[0], 0, "ZWJ: ", st);
    c = write_grapheme_to_row(&mut grid[0], c, "👨‍👩‍👧‍👦", true, st);
    c = write_text_to_row(&mut grid[0], c, " ", st);
    c = write_grapheme_to_row(&mut grid[0], c, "🇯🇵", true, st);
    c = write_text_to_row(&mut grid[0], c, " ", st);
    c = write_grapheme_to_row(&mut grid[0], c, "👍🏽", true, st);
    c = write_text_to_row(&mut grid[0], c, " ", st);
    let _ = write_grapheme_to_row(&mut grid[0], c, "1️⃣", true, st);

    // Row 1: Combining marks (single-width grapheme clusters)
    let mut c = write_text_to_row(&mut grid[1], 0, "Comb: ", st);
    c = write_grapheme_to_row(&mut grid[1], c, "e\u{0301}", false, st);
    c = write_text_to_row(&mut grid[1], c, " ", st);
    c = write_grapheme_to_row(&mut grid[1], c, "a\u{0308}\u{0323}", false, st);
    c = write_text_to_row(&mut grid[1], c, " ", st);
    let _ = write_grapheme_to_row(&mut grid[1], c, "n\u{0303}", false, st);

    let snap = Message::GridSnapshot {
        terminal_ref: tref,
        frame_seq: 1,
        cols,
        rows,
        screen: ScreenKind::Normal,
        cursor: CursorState {
            col: 0,
            row: 2,
            visible: true,
            shape: CursorShape::Block,
            blinking: true,
        },
        modes: TerminalModes(TerminalModes::AUTO_WRAP),
        title: "emoji-graphemes".into(),
        scrollback_lines: 0,
        rows_data: grid,
    };
    push_msg_frames(
        &mut bytes,
        &mut wire_frames,
        &mut logical_msgs,
        0,
        &snap,
        DEFAULT_MAX_FRAME_PAYLOAD_LEN,
        1,
    )?;

    Ok(FixtureSpec {
        name: "emoji_graphemes.hmx",
        description: "Multi-codepoint UTF-8 grapheme clusters (ZWJ family, flags, skin tone, combining marks)",
        bytes,
        wire_frame_count: wire_frames,
        logical_message_count: logical_msgs,
    })
}

fn build_cursor_shapes_and_modes() -> Result<FixtureSpec, ProtocolError> {
    let mut bytes = Vec::new();
    let mut wire_frames = 0;
    let mut logical_msgs = 0;
    let tref = TerminalRef::new(1006, 1);
    let cols = 36u16;
    let rows = 4u16;

    let mut base_grid = vec![GridRow::blank(cols); usize::from(rows)];
    write_text_to_row(
        &mut base_grid[0],
        0,
        "Cursor shape & mode transitions",
        CellStyle::default(),
    );

    let snap = Message::GridSnapshot {
        terminal_ref: tref,
        frame_seq: 1,
        cols,
        rows,
        screen: ScreenKind::Normal,
        cursor: CursorState {
            col: 0,
            row: 1,
            visible: true,
            shape: CursorShape::Block,
            blinking: true,
        },
        modes: TerminalModes(TerminalModes::AUTO_WRAP),
        title: "cursor-shapes".into(),
        scrollback_lines: 0,
        rows_data: base_grid,
    };
    push_msg_frames(
        &mut bytes,
        &mut wire_frames,
        &mut logical_msgs,
        0,
        &snap,
        DEFAULT_MAX_FRAME_PAYLOAD_LEN,
        1,
    )?;

    let transitions = [
        (
            2u64,
            CursorState {
                col: 4,
                row: 1,
                visible: true,
                shape: CursorShape::Underline,
                blinking: false,
            },
            TerminalModes(TerminalModes::AUTO_WRAP | TerminalModes::BRACKETED_PASTE),
            "shape=Underline",
        ),
        (
            3u64,
            CursorState {
                col: 8,
                row: 1,
                visible: true,
                shape: CursorShape::Bar,
                blinking: true,
            },
            TerminalModes(
                TerminalModes::AUTO_WRAP
                    | TerminalModes::BRACKETED_PASTE
                    | TerminalModes::FOCUS_REPORTING
                    | TerminalModes::KITTY_KEYBOARD_ACTIVE,
            ),
            "shape=Bar + KittyKbd",
        ),
        (
            4u64,
            CursorState {
                col: 12,
                row: 2,
                visible: true,
                shape: CursorShape::HollowBlock,
                blinking: false,
            },
            TerminalModes(
                TerminalModes::AUTO_WRAP
                    | TerminalModes::MOUSE_ANY_EVENT
                    | TerminalModes::MOUSE_SGR_EXT,
            ),
            "shape=HollowBlock + MouseSGR",
        ),
        (
            5u64,
            CursorState {
                col: 0,
                row: 3,
                visible: false,
                shape: CursorShape::Block,
                blinking: false,
            },
            TerminalModes(TerminalModes::AUTO_WRAP | TerminalModes::SYNCHRONIZED_OUTPUT),
            "cursor=hidden + SyncOutput",
        ),
    ];

    for (seq, cursor, modes, label) in transitions {
        let mut row = GridRow::blank(cols);
        write_text_to_row(&mut row, 0, label, CellStyle::default());
        let upd = Message::GridUpdate {
            terminal_ref: tref,
            base_seq: seq - 1,
            frame_seq: seq,
            cols,
            rows,
            screen: ScreenKind::Normal,
            cursor,
            modes,
            title: None,
            scrollback_lines: 0,
            dirty_rows: vec![DirtyRow { row_index: 2, row }],
        };
        push_msg_frames(
            &mut bytes,
            &mut wire_frames,
            &mut logical_msgs,
            0,
            &upd,
            DEFAULT_MAX_FRAME_PAYLOAD_LEN,
            seq as u32,
        )?;
    }

    Ok(FixtureSpec {
        name: "cursor_shapes_and_modes.hmx",
        description: "All cursor shapes (Block, Underline, Bar, HollowBlock), visibility/blink toggles, and terminal modes",
        bytes,
        wire_frame_count: wire_frames,
        logical_message_count: logical_msgs,
    })
}

fn build_interleaved_streams_and_fragmentation() -> Result<FixtureSpec, ProtocolError> {
    let mut bytes = Vec::new();
    let mut wire_frames = 0;
    let mut logical_msgs = 0;

    let term_a = TerminalRef::new(0xA001, 1);
    let term_b = TerminalRef::new(0xB002, 3);

    // Build a large colorful snapshot for term_a that requires fragmentation at 1024-byte frame ceiling
    let cols_a = 80u16;
    let rows_a = 20u16;
    let mut grid_a = Vec::with_capacity(usize::from(rows_a));
    for r in 0..usize::from(rows_a) {
        let mut row = GridRow::blank(cols_a);
        for (c, cell) in row.cells.iter_mut().enumerate() {
            *cell = Cell::ascii(
                char::from(b'A' + ((r + c) % 26) as u8),
                CellStyle {
                    fg: Color::Rgb((c * 3) as u8, (r * 12) as u8, 200),
                    bg: Color::Rgb(15, 20, 30),
                    hyperlink_id: if r == 0 && c < 8 { 1 } else { 0 },
                    ..CellStyle::default()
                },
            );
        }
        grid_a.push(row);
    }

    let snap_a = Message::GridSnapshot {
        terminal_ref: term_a,
        frame_seq: 1,
        cols: cols_a,
        rows: rows_a,
        screen: ScreenKind::Normal,
        cursor: CursorState {
            col: 0,
            row: 0,
            visible: true,
            shape: CursorShape::Block,
            blinking: true,
        },
        modes: TerminalModes(TerminalModes::AUTO_WRAP),
        title: "stream-A-fragmented".into(),
        scrollback_lines: 10,
        rows_data: grid_a,
    };

    let frag_limit = 1024u32;
    let frames_a = snap_a.to_frames(0, frag_limit, 42)?;
    assert!(
        frames_a.len() >= 3,
        "term_a snapshot should fragment into >= 3 wire frames"
    );

    // Small unfragmented snapshot + update for high-priority term_b
    let mut grid_b = vec![GridRow::blank(32); 4];
    write_text_to_row(
        &mut grid_b[0],
        0,
        "high-priority term B",
        CellStyle::default(),
    );
    let snap_b = Message::GridSnapshot {
        terminal_ref: term_b,
        frame_seq: 1,
        cols: 32,
        rows: 4,
        screen: ScreenKind::Normal,
        cursor: CursorState {
            col: 20,
            row: 0,
            visible: true,
            shape: CursorShape::Bar,
            blinking: true,
        },
        modes: TerminalModes(TerminalModes::AUTO_WRAP),
        title: "stream-B-priority".into(),
        scrollback_lines: 0,
        rows_data: grid_b,
    };
    let mut dirty_b = GridRow::blank(32);
    write_text_to_row(
        &mut dirty_b,
        0,
        "term B interactive echo!",
        CellStyle::default(),
    );
    let upd_b = Message::GridUpdate {
        terminal_ref: term_b,
        base_seq: 1,
        frame_seq: 2,
        cols: 32,
        rows: 4,
        screen: ScreenKind::Normal,
        cursor: CursorState {
            col: 24,
            row: 1,
            visible: true,
            shape: CursorShape::Bar,
            blinking: true,
        },
        modes: TerminalModes(TerminalModes::AUTO_WRAP),
        title: None,
        scrollback_lines: 0,
        dirty_rows: vec![DirtyRow {
            row_index: 1,
            row: dirty_b,
        }],
    };

    // Emit fragment 0 of term_a, interleave snap_b, emit fragment 1 of term_a, interleave upd_b, then rest of term_a!
    bytes.extend_from_slice(&frames_a[0].encode_to_vec()?);
    wire_frames += 1;

    push_msg_frames(
        &mut bytes,
        &mut wire_frames,
        &mut logical_msgs,
        0,
        &snap_b,
        frag_limit,
        43,
    )?;

    bytes.extend_from_slice(&frames_a[1].encode_to_vec()?);
    wire_frames += 1;

    push_msg_frames(
        &mut bytes,
        &mut wire_frames,
        &mut logical_msgs,
        0,
        &upd_b,
        frag_limit,
        44,
    )?;

    for f in &frames_a[2..] {
        bytes.extend_from_slice(&f.encode_to_vec()?);
        wire_frames += 1;
    }
    logical_msgs += 1; // snap_a completed

    // Ordered capability-gated one-shot terminal events for term_a
    let events = [
        TerminalEvent::HyperlinkDefine {
            hyperlink_id: 1,
            uri: "https://github.com/shllai/hexomux".into(),
            id_param: Some("repo".into()),
        },
        TerminalEvent::Progress {
            state: ProgressState::Normal,
            percent: 65,
        },
        TerminalEvent::ClipboardSet {
            target: ClipboardTarget::Clipboard,
            data: b"hexomux-v1".to_vec(),
        },
        TerminalEvent::FocusChanged { focused: true },
        TerminalEvent::MouseModeChanged {
            tracking: MouseTrackingMode::ButtonEvent,
            sgr_encoding: true,
        },
        TerminalEvent::Bell,
    ];
    for (idx, ev) in events.into_iter().enumerate() {
        let msg = Message::TerminalEvent {
            terminal_ref: term_a,
            event_seq: (idx as u64) + 1,
            event: ev,
        };
        push_msg_frames(
            &mut bytes,
            &mut wire_frames,
            &mut logical_msgs,
            0,
            &msg,
            frag_limit,
            100 + idx as u32,
        )?;
    }

    Ok(FixtureSpec {
        name: "interleaved_streams_and_fragmentation.hmx",
        description: "Interleaved multi-terminal streams with fragmented snapshot + priority delta + ordered one-shot events",
        bytes,
        wire_frame_count: wire_frames,
        logical_message_count: logical_msgs,
    })
}

fn build_metadata_ownership_and_lifecycle() -> Result<FixtureSpec, ProtocolError> {
    let mut bytes = Vec::new();
    let mut wire_frames = 0;
    let mut logical_msgs = 0;
    let tref = TerminalRef::new(0xC001, 2);
    let restorable_ref = TerminalRef::new(0xC002, 1);

    let hello = Message::Hello {
        client_min_version: PROTOCOL_VERSION_V1,
        client_max_version: PROTOCOL_VERSION_V1,
        capabilities: Capabilities::ALL_V1,
        max_frame_payload_len: DEFAULT_MAX_FRAME_PAYLOAD_LEN,
        client_name: "hexomux-golden-v1-ext".into(),
    };
    let welcome = Message::Welcome {
        negotiated_version: PROTOCOL_VERSION_V1,
        server_capabilities: Capabilities::ALL_V1,
        negotiated_capabilities: Capabilities::ALL_V1,
        max_frame_payload_len: DEFAULT_MAX_FRAME_PAYLOAD_LEN,
        max_paste_len: MAX_PASTE_LEN as u32,
        server_name: "hexomux-mock-v1".into(),
        server_instance_id: 0x0001_0002_0003_0005,
    };

    let running_info = TerminalInfo {
        terminal_ref: tref,
        cols: 48,
        rows: 6,
        state: TerminalState::Running,
        title: "agent-shell".into(),
        created_at_ms: 1_766_800_000_000,
    };
    let restorable_info = TerminalInfo {
        terminal_ref: restorable_ref,
        cols: 80,
        rows: 24,
        state: TerminalState::Restorable,
        title: "restored-build".into(),
        created_at_ms: 1_766_799_000_000,
    };

    let mut labels = BTreeMap::new();
    labels.insert("role".into(), "builder".into());
    labels.insert("workspace".into(), "hexomux".into());

    let mut rows_data = vec![GridRow::blank(48); 6];
    let green = CellStyle {
        fg: Color::Indexed(10),
        attrs: CellAttrs(CellAttrs::BOLD),
        ..CellStyle::default()
    };
    write_text_to_row(&mut rows_data[0], 0, "HEXOMUX METADATA & OWNERSHIP", green);
    write_text_to_row(
        &mut rows_data[1],
        0,
        "cwd=/work/hexomux fg=cargo owner=true",
        CellStyle::default(),
    );

    let seq_msgs: Vec<(u32, Message)> = vec![
        (1, hello),
        (1, welcome),
        (
            2,
            Message::TerminalListResponse {
                terminals: vec![running_info.clone(), restorable_info.clone()],
            },
        ),
        (
            3,
            Message::TerminalDescribe {
                terminal_id: tref.terminal_id,
                incarnation: Some(tref.incarnation),
            },
        ),
        (
            3,
            Message::TerminalDescribeResponse {
                details: TerminalDetails {
                    info: running_info.clone(),
                    cwd: "/work/hexomux".into(),
                    shell_pid: Some(12000),
                    foreground_pid: Some(12042),
                    foreground_comm: Some("cargo".into()),
                    argv: vec!["/bin/zsh".into()],
                    labels: labels.clone(),
                    owner_connected: true,
                    subscriber_count: 2,
                },
            },
        ),
        (
            4,
            Message::TerminalSetLabels {
                terminal_id: tref.terminal_id,
                incarnation: Some(tref.incarnation),
                replace: false,
                set: labels,
                remove: vec!["stale".into()],
            },
        ),
        (4, Message::Ok),
        (
            5,
            Message::Subscribe {
                terminal_id: tref.terminal_id,
                incarnation: Some(tref.incarnation),
                priority: SubscriptionPriority::High,
                max_fps: 60,
                flags: SubscribeFlags(
                    SubscribeFlags::REQUEST_INITIAL_SNAPSHOT
                        | SubscribeFlags::INCLUDE_EVENTS
                        | SubscribeFlags::TAKE_OWNERSHIP,
                ),
            },
        ),
        (
            5,
            Message::SubscribeResponse {
                terminal_ref: tref,
                priority: SubscriptionPriority::High,
                effective_max_fps: 60,
            },
        ),
        (
            0,
            Message::GridSnapshot {
                terminal_ref: tref,
                frame_seq: 1,
                cols: 48,
                rows: 6,
                screen: ScreenKind::Normal,
                cursor: CursorState {
                    col: 0,
                    row: 2,
                    visible: true,
                    shape: CursorShape::Block,
                    blinking: false,
                },
                modes: TerminalModes(TerminalModes::AUTO_WRAP),
                title: "agent-shell".into(),
                scrollback_lines: 10,
                rows_data,
            },
        ),
        (
            0,
            Message::TerminalEvent {
                terminal_ref: tref,
                event_seq: 1,
                event: TerminalEvent::OwnershipChanged {
                    owner_connected: true,
                    is_owner: true,
                },
            },
        ),
        (
            0,
            Message::TerminalEvent {
                terminal_ref: tref,
                event_seq: 2,
                event: TerminalEvent::OwnershipChanged {
                    owner_connected: false,
                    is_owner: false,
                },
            },
        ),
        (6, Message::SubscribeLifecycle),
        (6, Message::Ok),
        (
            0,
            Message::LifecycleEvent {
                seq: 1,
                event: LifecycleEvent::Created {
                    info: running_info.clone(),
                },
            },
        ),
        (
            0,
            Message::LifecycleEvent {
                seq: 2,
                event: LifecycleEvent::TitleChanged {
                    terminal_ref: tref,
                    title: "cargo test".into(),
                },
            },
        ),
        (
            0,
            Message::LifecycleEvent {
                seq: 3,
                event: LifecycleEvent::CwdChanged {
                    terminal_ref: tref,
                    cwd: "/work/hexomux/crates".into(),
                },
            },
        ),
        (
            0,
            Message::LifecycleEvent {
                seq: 4,
                event: LifecycleEvent::Exited {
                    terminal_ref: tref,
                    exit_code: Some(0),
                    signal: None,
                },
            },
        ),
        (
            0,
            Message::LifecycleEvent {
                seq: 5,
                event: LifecycleEvent::Respawned {
                    info: TerminalInfo {
                        terminal_ref: TerminalRef::new(0xC001, 3),
                        ..running_info
                    },
                },
            },
        ),
        (
            0,
            Message::LifecycleEvent {
                seq: 6,
                event: LifecycleEvent::Closed {
                    terminal_ref: restorable_ref,
                },
            },
        ),
        (7, Message::UnsubscribeLifecycle),
        (7, Message::Ok),
    ];

    for (idx, (req_id, msg)) in seq_msgs.iter().enumerate() {
        push_msg_frames(
            &mut bytes,
            &mut wire_frames,
            &mut logical_msgs,
            *req_id,
            msg,
            DEFAULT_MAX_FRAME_PAYLOAD_LEN,
            (idx + 1) as u32,
        )?;
    }

    Ok(FixtureSpec {
        name: "metadata_ownership_and_lifecycle.hmx",
        description: "Restorable state, TERMINAL_DESCRIBE/SET_LABELS, TAKE_OWNERSHIP + OwnershipChanged, and SUBSCRIBE_LIFECYCLE stream",
        bytes,
        wire_frame_count: wire_frames,
        logical_message_count: logical_msgs,
    })
}

/// Deterministically generate the entire golden v1 binary fixture corpus.
pub fn build_all_fixtures() -> Result<Vec<FixtureSpec>, ProtocolError> {
    Ok(vec![
        build_normal_screen_basic()?,
        build_alternate_screen_switch()?,
        build_truecolor_gradient()?,
        build_wide_cjk_and_wraps()?,
        build_emoji_graphemes()?,
        build_cursor_shapes_and_modes()?,
        build_interleaved_streams_and_fragmentation()?,
        build_metadata_ownership_and_lifecycle()?,
    ])
}

/// Write all golden fixtures plus `manifest.txt` to `dir`.
pub fn write_fixtures_to_dir(dir: &Path) -> Result<Vec<FixtureSpec>, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("create_dir_all: {e}"))?;
    let specs = build_all_fixtures().map_err(|e| format!("build_all_fixtures: {e}"))?;
    let mut manifest = String::from("# HexoMux Wire Protocol v1 Golden Fixtures\n");
    manifest.push_str(
        "# Format: <filename> | <bytes> | <wire_frames> | <logical_messages> | <description>\n",
    );
    for spec in &specs {
        let path = dir.join(spec.name);
        std::fs::write(&path, &spec.bytes).map_err(|e| format!("write {}: {e}", path.display()))?;
        manifest.push_str(&format!(
            "{} | {} | {} | {} | {}\n",
            spec.name,
            spec.bytes.len(),
            spec.wire_frame_count,
            spec.logical_message_count,
            spec.description
        ));
    }
    std::fs::write(dir.join("manifest.txt"), manifest)
        .map_err(|e| format!("write manifest.txt: {e}"))?;
    Ok(specs)
}

fn validate_row_invariants(row: &GridRow, cols: u16) -> Result<(), String> {
    if row.cells.len() != usize::from(cols) {
        return Err(format!(
            "row has {} cells, expected {cols}",
            row.cells.len()
        ));
    }
    let mut expect_tail = false;
    for (col_idx, cell) in row.cells.iter().enumerate() {
        if expect_tail {
            if cell.width != CellWidth::SpacerTail {
                return Err(format!(
                    "col {col_idx}: Wide cell was not followed by SpacerTail (found {:?})",
                    cell.width
                ));
            }
            expect_tail = false;
            continue;
        }
        match cell.width {
            CellWidth::Normal => {}
            CellWidth::Wide => {
                if col_idx + 1 >= row.cells.len() {
                    return Err(format!(
                        "col {col_idx}: Wide cell at final column without room for SpacerTail"
                    ));
                }
                expect_tail = true;
            }
            CellWidth::SpacerTail => {
                return Err(format!(
                    "col {col_idx}: stray SpacerTail without preceding Wide cell"
                ));
            }
            CellWidth::SpacerHead => {
                if col_idx + 1 != row.cells.len() {
                    return Err(format!(
                        "col {col_idx}: SpacerHead must only appear at last column"
                    ));
                }
                if !row.flags.is_wrapped() {
                    return Err(format!(
                        "col {col_idx}: SpacerHead requires WRAPPED row flag"
                    ));
                }
            }
        }
        if let CellContent::Grapheme(ref g) = cell.content {
            if g.is_empty() {
                return Err(format!("col {col_idx}: empty grapheme string"));
            }
        }
    }
    Ok(())
}

/// Decode a binary `.hmx` stream and verify all Wire Protocol v1 framing, sequencing, and grid invariants.
pub fn verify_fixture_bytes(bytes: &[u8]) -> Result<(FixtureSummary, Vec<(u32, Message)>), String> {
    let mut offset = 0usize;
    let mut reassembler = FragmentReassembler::new();
    let mut messages = Vec::new();
    let mut wire_frame_count = 0usize;
    let mut fragmented_frames = 0usize;

    while offset < bytes.len() {
        let (frame, consumed) =
            Frame::decode_from_slice(&bytes[offset..], DEFAULT_MAX_FRAME_PAYLOAD_LEN)
                .map_err(|e| format!("frame decode error at byte {offset}: {e}"))?;
        offset += consumed;
        wire_frame_count += 1;
        if frame.header.flags.is_fragmented() {
            fragmented_frames += 1;
        }
        if let Some(reassembled) = reassembler
            .push(frame)
            .map_err(|e| format!("reassembly error at byte {offset}: {e}"))?
        {
            let decoded = Message::from_reassembled(&reassembled)
                .map_err(|e| format!("message decode error at byte {offset}: {e}"))?;
            messages.push(decoded);
        }
    }

    if reassembler.inflight_count() != 0 {
        return Err(format!(
            "stream ended with {} incomplete fragmented message(s)",
            reassembler.inflight_count()
        ));
    }

    let mut last_frame_seq: HashMap<TerminalRef, (u64, u16, u16)> = HashMap::new();
    let mut last_event_seq: HashMap<TerminalRef, u64> = HashMap::new();
    let mut last_lifecycle_seq = 0u64;
    let mut snapshots = 0usize;
    let mut updates = 0usize;
    let mut events = 0usize;

    for (_, msg) in &messages {
        match msg {
            Message::GridSnapshot {
                terminal_ref,
                frame_seq,
                cols,
                rows,
                cursor,
                rows_data,
                ..
            } => {
                snapshots += 1;
                if cursor.col >= *cols || cursor.row >= *rows {
                    return Err(format!(
                        "snapshot cursor ({}, {}) out of bounds ({cols}x{rows})",
                        cursor.col, cursor.row
                    ));
                }
                if rows_data.len() != usize::from(*rows) {
                    return Err("snapshot row count mismatch".into());
                }
                for row in rows_data {
                    validate_row_invariants(row, *cols)?;
                }
                if let Some((prev_seq, _, _)) = last_frame_seq.get(terminal_ref) {
                    if *frame_seq <= *prev_seq {
                        return Err(format!(
                            "non-monotonic snapshot frame_seq {frame_seq} <= {prev_seq}"
                        ));
                    }
                }
                last_frame_seq.insert(*terminal_ref, (*frame_seq, *cols, *rows));
            }
            Message::GridUpdate {
                terminal_ref,
                base_seq,
                frame_seq,
                cols,
                rows,
                cursor,
                dirty_rows,
                ..
            } => {
                updates += 1;
                if cursor.col >= *cols || cursor.row >= *rows {
                    return Err(format!(
                        "update cursor ({}, {}) out of bounds ({cols}x{rows})",
                        cursor.col, cursor.row
                    ));
                }
                let Some((prev_seq, prev_cols, prev_rows)) = last_frame_seq.get(terminal_ref)
                else {
                    return Err("GridUpdate arrived before initial GridSnapshot".into());
                };
                if *base_seq != *prev_seq {
                    return Err(format!(
                        "GridUpdate base_seq {base_seq} != last frame_seq {prev_seq}"
                    ));
                }
                if *cols != *prev_cols || *rows != *prev_rows {
                    return Err("GridUpdate dimensions changed without GridSnapshot".into());
                }
                for dirty in dirty_rows {
                    validate_row_invariants(&dirty.row, *cols)?;
                }
                last_frame_seq.insert(*terminal_ref, (*frame_seq, *cols, *rows));
            }
            Message::ScrollbackPage {
                cols,
                rows,
                first_line_id,
                earliest_line_id,
                flags,
                ..
            } => {
                for row in rows {
                    validate_row_invariants(row, *cols)?;
                }
                if !rows.is_empty() && *first_line_id < *earliest_line_id {
                    return Err(format!(
                        "ScrollbackPage first_line_id {first_line_id} < earliest_line_id {earliest_line_id}"
                    ));
                }
                if flags.is_alt_screen_active() && !rows.is_empty() {
                    return Err("ScrollbackPage with ALT_SCREEN_ACTIVE must return 0 rows".into());
                }
            }
            Message::TerminalEvent {
                terminal_ref,
                event_seq,
                ..
            } => {
                events += 1;
                if let Some(prev) = last_event_seq.get(terminal_ref) {
                    if *event_seq <= *prev {
                        return Err(format!("non-monotonic event_seq {event_seq} <= {prev}"));
                    }
                }
                last_event_seq.insert(*terminal_ref, *event_seq);
            }
            Message::LifecycleEvent { seq, .. } => {
                if *seq <= last_lifecycle_seq {
                    return Err(format!(
                        "non-monotonic lifecycle seq {seq} <= {last_lifecycle_seq}"
                    ));
                }
                last_lifecycle_seq = *seq;
            }
            _ => {}
        }
    }

    let summary = FixtureSummary {
        wire_frame_count,
        logical_message_count: messages.len(),
        snapshots,
        updates,
        events,
        fragmented_frames,
        terminal_refs_seen: last_frame_seq.len(),
    };
    Ok((summary, messages))
}
