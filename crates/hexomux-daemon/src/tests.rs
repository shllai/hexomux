use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hexomux_proto::{
    connect_unix_stream, Capabilities, CellAttrs, CellContent, CellWidth, ClipboardTarget, Color,
    CursorShape, ErrorCode, FragmentReassembler, Frame, FrameHeader, FramedConn, GridRow,
    Incarnation, KeyCode, KeyEventKind, Message, Modifiers, MouseButton, MouseEventKind,
    MouseTrackingMode, ProgressState, ScreenKind, ScrollbackAnchor, SubscribeFlags,
    SubscriptionPriority, TerminalEvent, TerminalId, TerminalModes, TerminalRef, TerminalState,
    DEFAULT_MAX_FRAME_PAYLOAD_LEN, FRAME_HEADER_LEN, MAX_PASTE_LEN, MIN_FRAME_PAYLOAD_LEN,
    PROTOCOL_VERSION_V1,
};

use crate::manifest::{split_labels_from_env, Manifest, TerminalDescriptor};
use crate::scheduler::{BackpressureConfig, OutboundStager, StagingBudget};
use crate::server::{spawn_daemon, DaemonConfig};
use crate::shard::ScrollbackLimits;
use crate::vt::VtEngine;

#[test]
fn manifest_atomic_roundtrip_and_permissions() {
    let dir = std::env::temp_dir().join(format!("hexomux-manifest-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("manifest.json");

    let mut labels = BTreeMap::new();
    labels.insert("role".into(), "worker".into());
    labels.insert("env".into(), "ci".into());

    let mut manifest = Manifest::default();
    let tid = manifest.alloc_terminal_id();
    manifest.upsert(TerminalDescriptor {
        terminal_id: tid,
        incarnation: 2,
        cwd: "/tmp".into(),
        argv: vec!["/bin/sh".into(), "-c".into(), "echo hi".into()],
        env: vec![("FOO".into(), "BAR".into())],
        cols: 120,
        rows: 40,
        labels,
        created_at_ms: 1_700_000_000_000,
    });
    manifest.save_atomic(&path).unwrap();

    let meta = std::fs::metadata(&path).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);

    let reloaded = Manifest::load(&path).unwrap();
    assert_eq!(reloaded, manifest);
    assert!(reloaded.next_terminal_id > tid);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn split_labels_extracts_reserved_prefix() {
    let env = vec![
        ("PATH".into(), "/usr/bin".into()),
        ("HEXOMUX_LABEL_team".into(), "core".into()),
        ("HEXOMUX_LABEL_tier".into(), "gold".into()),
        ("HEXOMUX_LABEL_".into(), "ignored".into()),
    ];
    let (clean, labels) = split_labels_from_env(env);
    assert_eq!(clean.len(), 2);
    assert_eq!(labels.get("team").map(String::as_str), Some("core"));
    assert_eq!(labels.get("tier").map(String::as_str), Some("gold"));
}

#[test]
fn vt_engine_truecolor_bce_cjk_graphemes_alt_screen_and_resize() {
    let mut vt = VtEngine::new(20, 6).unwrap();
    let tref = TerminalRef::new(1001, 1);

    // 1. Truecolor fg/bg + curly colored underline + BCE erase to EOL
    let base_seq = vt.grid().frame_seq;
    let out = vt
        .feed(b"\x1b[38;2;18;52;86m\x1b[48;2;171;205;239m\x1b[4:3m\x1b[58;2;255;128;0mA\x1b[0m\x1b[48;2;10;20;30m\x1b[K\x1b[0m")
        .unwrap();
    assert!(out.grid_changed);

    let (_, update) = vt
        .grid()
        .frame_for_subscriber(tref, base_seq, false)
        .unwrap();
    match update {
        Message::GridUpdate { dirty_rows, .. } => {
            assert_eq!(dirty_rows.len(), 1);
            assert_eq!(dirty_rows[0].row_index, 0);
            let c0 = &dirty_rows[0].row.cells[0];
            assert_eq!(c0.content, CellContent::Char('A'));
            assert_eq!(c0.style.fg, Color::Rgb(18, 52, 86));
            assert_eq!(c0.style.bg, Color::Rgb(171, 205, 239));
            assert_eq!(c0.style.underline_color, Color::Rgb(255, 128, 0));
            assert_ne!(c0.style.attrs.0 & CellAttrs::UNDERLINE_CURLY, 0);

            // BCE-filled cell at col 5 has RGB background even with Empty content
            let c5 = &dirty_rows[0].row.cells[5];
            assert_eq!(c5.content, CellContent::Empty);
            assert_eq!(c5.style.bg, Color::Rgb(10, 20, 30));
        }
        other => panic!("expected GridUpdate, got {other:?}"),
    }

    // 2. Wide CJK + ZWJ emoji grapheme cluster
    vt.feed("\r\n漢字 e\u{0301} \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}|".as_bytes())
        .unwrap();
    let row1 = vt.grid().decode_row(1).unwrap();
    assert_eq!(row1.cells[0].content, CellContent::Char('漢'));
    assert_eq!(row1.cells[0].width, CellWidth::Wide);
    assert_eq!(row1.cells[1].width, CellWidth::SpacerTail);
    assert_eq!(
        row1.cells[5].content,
        CellContent::Grapheme("e\u{0301}".into())
    );
    assert_eq!(
        row1.cells[7].content,
        CellContent::Grapheme("\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}".into())
    );
    assert_eq!(row1.cells[7].width, CellWidth::Wide);
    assert_eq!(row1.cells[9].content, CellContent::Char('|'));

    // 3. Alternate screen forces atomic snapshot
    let before_alt = vt.grid().frame_seq;
    vt.feed(b"\x1b[?1049h\x1b[H\x1b[6 qALT").unwrap();
    let (_, snap) = vt
        .grid()
        .frame_for_subscriber(tref, before_alt, false)
        .unwrap();
    match snap {
        Message::GridSnapshot {
            screen,
            cursor,
            modes,
            rows_data,
            ..
        } => {
            assert_eq!(screen, ScreenKind::Alternate);
            assert_eq!(cursor.shape, CursorShape::Bar);
            assert_ne!(modes.0 & TerminalModes::ALT_SCREEN, 0);
            assert_eq!(rows_data[0].cells[0].content, CellContent::Char('A'));
            assert_eq!(rows_data[0].cells[1].content, CellContent::Char('L'));
            assert_eq!(rows_data[0].cells[2].content, CellContent::Char('T'));
        }
        other => panic!("expected GridSnapshot on alt-screen switch, got {other:?}"),
    }

    // Return to normal screen -> snapshot restores primary grid
    let before_norm = vt.grid().frame_seq;
    vt.feed(b"\x1b[?1049l").unwrap();
    let (_, norm_snap) = vt
        .grid()
        .frame_for_subscriber(tref, before_norm, false)
        .unwrap();
    assert!(matches!(
        norm_snap,
        Message::GridSnapshot {
            screen: ScreenKind::Normal,
            ..
        }
    ));

    // 4. Resize forces atomic snapshot
    let before_resize = vt.grid().frame_seq;
    vt.resize(40, 10, 0, 0).unwrap();
    let (_, resize_snap) = vt
        .grid()
        .frame_for_subscriber(tref, before_resize, false)
        .unwrap();
    assert!(matches!(
        resize_snap,
        Message::GridSnapshot {
            cols: 40,
            rows: 10,
            ..
        }
    ));
}

#[test]
fn vt_engine_key_encoding_and_bracketed_paste_sanitization() {
    let mut vt = VtEngine::new(80, 24).unwrap();
    // Normal mode Up arrow -> ESC [ A
    let up = vt
        .encode_key(KeyCode::Up, Modifiers::NONE, KeyEventKind::Press, true)
        .unwrap();
    assert_eq!(up, b"\x1b[A");

    // Modified arrows
    let ctrl_up = vt
        .encode_key(
            KeyCode::Up,
            Modifiers(Modifiers::CTRL),
            KeyEventKind::Press,
            true,
        )
        .unwrap();
    assert_eq!(ctrl_up, b"\x1b[1;5A");
    let shift_right = vt
        .encode_key(
            KeyCode::Right,
            Modifiers(Modifiers::SHIFT),
            KeyEventKind::Press,
            true,
        )
        .unwrap();
    assert_eq!(shift_right, b"\x1b[1;2C");
    let alt_left = vt
        .encode_key(
            KeyCode::Left,
            Modifiers(Modifiers::ALT),
            KeyEventKind::Press,
            true,
        )
        .unwrap();
    assert_eq!(alt_left, b"\x1b[1;3D");

    // Ctrl+C, Ctrl+D, Alt+x, Meta+x, Ctrl+Alt+a
    assert_eq!(
        vt.encode_key(
            KeyCode::Char('c'),
            Modifiers(Modifiers::CTRL),
            KeyEventKind::Press,
            true,
        )
        .unwrap(),
        b"\x03"
    );
    assert_eq!(
        vt.encode_key(
            KeyCode::Char('d'),
            Modifiers(Modifiers::CTRL),
            KeyEventKind::Press,
            true,
        )
        .unwrap(),
        b"\x04"
    );
    assert_eq!(
        vt.encode_key(
            KeyCode::Char('x'),
            Modifiers(Modifiers::ALT),
            KeyEventKind::Press,
            true,
        )
        .unwrap(),
        b"\x1bx"
    );
    assert_eq!(
        vt.encode_key(
            KeyCode::Char('x'),
            Modifiers(Modifiers::META),
            KeyEventKind::Press,
            true,
        )
        .unwrap(),
        b"\x1bx"
    );
    assert_eq!(
        vt.encode_key(
            KeyCode::Char('a'),
            Modifiers(Modifiers::CTRL | Modifiers::ALT),
            KeyEventKind::Press,
            true,
        )
        .unwrap(),
        b"\x1b\x01"
    );

    // Shift+Tab -> backtab ESC [ Z
    assert_eq!(
        vt.encode_key(
            KeyCode::Tab,
            Modifiers(Modifiers::SHIFT),
            KeyEventKind::Press,
            true,
        )
        .unwrap(),
        b"\x1b[Z"
    );

    // Special keys & function keys
    assert_eq!(
        vt.encode_key(KeyCode::Enter, Modifiers::NONE, KeyEventKind::Press, true)
            .unwrap(),
        b"\r"
    );
    assert_eq!(
        vt.encode_key(KeyCode::Escape, Modifiers::NONE, KeyEventKind::Press, true)
            .unwrap(),
        b"\x1b"
    );
    assert_eq!(
        vt.encode_key(
            KeyCode::Backspace,
            Modifiers::NONE,
            KeyEventKind::Press,
            true
        )
        .unwrap(),
        b"\x7f"
    );
    assert_eq!(
        vt.encode_key(KeyCode::Delete, Modifiers::NONE, KeyEventKind::Press, true)
            .unwrap(),
        b"\x1b[3~"
    );
    assert_eq!(
        vt.encode_key(KeyCode::F(1), Modifiers::NONE, KeyEventKind::Press, true)
            .unwrap(),
        b"\x1bOP"
    );
    assert_eq!(
        vt.encode_key(KeyCode::F(12), Modifiers::NONE, KeyEventKind::Press, true)
            .unwrap(),
        b"\x1b[24~"
    );

    // Shifted ASCII & multi-byte UTF-8 chars
    assert_eq!(
        vt.encode_key(
            KeyCode::Char('A'),
            Modifiers::NONE,
            KeyEventKind::Press,
            true
        )
        .unwrap(),
        b"A"
    );
    assert_eq!(
        vt.encode_key(
            KeyCode::Char('!'),
            Modifiers::NONE,
            KeyEventKind::Press,
            true
        )
        .unwrap(),
        b"!"
    );
    assert_eq!(
        vt.encode_key(
            KeyCode::Char('漢'),
            Modifiers::NONE,
            KeyEventKind::Press,
            true
        )
        .unwrap(),
        "漢".as_bytes()
    );

    // Release events are suppressed when Kitty keyboard protocol is inactive
    assert!(vt
        .encode_key(
            KeyCode::Char('a'),
            Modifiers::NONE,
            KeyEventKind::Release,
            true
        )
        .unwrap()
        .is_empty());
    assert!(vt
        .encode_key(KeyCode::Up, Modifiers::NONE, KeyEventKind::Release, true)
        .unwrap()
        .is_empty());

    // Application cursor keys (DECCKM) -> ESC O A
    vt.feed(b"\x1b[?1h").unwrap();
    let app_up = vt
        .encode_key(KeyCode::Up, Modifiers::NONE, KeyEventKind::Press, true)
        .unwrap();
    assert_eq!(app_up, b"\x1bOA");

    // Bracketed paste off -> raw bytes unchanged
    assert_eq!(vt.format_paste(b"plain\npaste"), b"plain\npaste");

    // Bracketed paste on -> wraps & sanitizes embedded start/end sequences
    vt.feed(b"\x1b[?2004h").unwrap();
    let pasted = vt.format_paste(b"hello\x1b[201~evil\x1b[200~nested");
    assert_eq!(pasted, b"\x1b[200~helloevilnested\x1b[201~");
}

fn row_plain_text(row: &GridRow) -> String {
    let mut s = String::new();
    for cell in &row.cells {
        if matches!(cell.width, CellWidth::SpacerTail | CellWidth::SpacerHead) {
            continue;
        }
        match &cell.content {
            CellContent::Empty => s.push(' '),
            CellContent::Char(ch) => s.push(*ch),
            CellContent::Grapheme(g) => s.push_str(g),
        }
    }
    s.trim_end().to_owned()
}

#[test]
fn vt_scrollback_stable_anchors_live_output_unicode_wrap_alt_screen_and_reflow() {
    let mut vt = VtEngine::new(20, 5).unwrap();
    let tref = TerminalRef::new(42, 1);

    // Emit 35 lines including wide CJK, emoji grapheme, and soft-wrapped long line
    for i in 0..30 {
        vt.feed(format!("LINE-{i:03}\r\n").as_bytes()).unwrap();
    }
    vt.feed("WRAP-0123456789ABCDEFGH\r\n".as_bytes()).unwrap();
    vt.feed("UNI: 漢字 e\u{0301} \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\r\n".as_bytes())
        .unwrap();
    for i in 30..35 {
        vt.feed(format!("TAIL-{i:03}\r\n").as_bytes()).unwrap();
    }

    let seq_before_query = vt.grid().frame_seq;
    let total_expected = vt.grid().scrollback_lines;
    assert!(
        total_expected >= 30,
        "expected >= 30 scrollback lines, got {total_expected}"
    );

    // Page 1: newest 8 scrollback rows from bottom
    let page1 = vt
        .query_scrollback(tref, ScrollbackAnchor::OffsetFromBottom(0), 8, true)
        .unwrap();
    // Querying scrollback MUST NEVER bump frame_seq or dirty the live viewport!
    assert_eq!(vt.grid().frame_seq, seq_before_query);

    let (epoch1, first_id1, rows1) = match page1 {
        Message::ScrollbackPage {
            total_lines,
            offset_from_bottom,
            history_epoch,
            earliest_line_id,
            first_line_id,
            flags,
            cols,
            rows,
            ..
        } => {
            assert_eq!(total_lines, total_expected);
            assert_eq!(offset_from_bottom, 0);
            assert_eq!(cols, 20);
            assert_eq!(earliest_line_id, 1);
            assert_eq!(rows.len(), 8);
            assert!(flags.has_more_older());
            assert!(!flags.is_alt_screen_active());
            (history_epoch, first_line_id, rows)
        }
        other => panic!("expected ScrollbackPage, got {other:?}"),
    };

    // Now stream 12 MORE live lines into scrollback while client holds `first_id1`!
    for i in 100..112 {
        vt.feed(format!("LIVE-{i:03}\r\n").as_bytes()).unwrap();
    }
    assert_eq!(vt.grid().scrollback_lines, total_expected + 12);

    // Page 2 using stable anchor `BeforeLineId(first_id1)`: MUST return exact contiguous preceding
    // 8 rows with ZERO duplicates and ZERO gaps despite the 12 new live lines!
    let page2 = vt
        .query_scrollback(tref, ScrollbackAnchor::BeforeLineId(first_id1), 8, true)
        .unwrap();
    let (first_id2, rows2) = match page2 {
        Message::ScrollbackPage {
            history_epoch,
            first_line_id,
            rows,
            flags,
            ..
        } => {
            assert_eq!(history_epoch, epoch1);
            assert_eq!(rows.len(), 8);
            assert_eq!(first_line_id + (rows.len() as u64), first_id1);
            assert!(flags.has_more_older());
            (first_line_id, rows)
        }
        other => panic!("expected ScrollbackPage, got {other:?}"),
    };

    // Verify full scrollback contains wrapped row flag, wide CJK, and emoji grapheme cleanly
    let all_page = vt
        .query_scrollback(tref, ScrollbackAnchor::FromLineId(1), 512, true)
        .unwrap();
    let all_rows = match all_page {
        Message::ScrollbackPage {
            rows,
            first_line_id,
            ..
        } => {
            assert_eq!(first_line_id, 1);
            rows
        }
        other => panic!("expected ScrollbackPage, got {other:?}"),
    };
    assert_eq!(
        all_rows.len(),
        usize::try_from(vt.grid().scrollback_lines).unwrap()
    );

    // Exact continuity check between page2 and page1
    let idx2 = (first_id2 - 1) as usize;
    let idx1 = (first_id1 - 1) as usize;
    assert_eq!(idx2 + rows2.len(), idx1);
    assert_eq!(rows2, all_rows[idx2..idx1]);
    assert_eq!(rows1, all_rows[idx1..idx1 + rows1.len()]);

    // Verify soft-wrapped row, wide CJK, and emoji grapheme in scrollback
    assert!(all_rows
        .iter()
        .any(|r| r.flags.is_wrapped() && row_plain_text(r).starts_with("WRAP-0123456789ABCDE")));
    let uni_row = all_rows
        .iter()
        .find(|r| row_plain_text(r).starts_with("UNI:"))
        .expect("unicode row in scrollback");
    assert_eq!(uni_row.cells[5].content, CellContent::Char('漢'));
    assert_eq!(uni_row.cells[5].width, CellWidth::Wide);
    assert_eq!(uni_row.cells[6].width, CellWidth::SpacerTail);
    assert!(uni_row
        .cells
        .iter()
        .any(|c| c.content == CellContent::Grapheme("e\u{0301}".into())));
    assert!(uni_row.cells.iter().any(|c| c.content
        == CellContent::Grapheme("\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}".into())));

    // Alternate screen: scrollback query returns 0 rows + ALT_SCREEN_ACTIVE, preserving primary!
    vt.feed(b"\x1b[?1049h\x1b[HALT-ONLY").unwrap();
    let alt_page = vt
        .query_scrollback(tref, ScrollbackAnchor::OffsetFromBottom(0), 10, true)
        .unwrap();
    match alt_page {
        Message::ScrollbackPage {
            total_lines,
            first_line_id,
            flags,
            rows,
            ..
        } => {
            assert_eq!(total_lines, 0);
            assert_eq!(first_line_id, 0);
            assert!(rows.is_empty());
            assert!(flags.is_alt_screen_active());
        }
        other => panic!("expected alt ScrollbackPage, got {other:?}"),
    }

    // Return to primary screen: primary scrollback + anchors are intact!
    vt.feed(b"\x1b[?1049l").unwrap();
    let restored_page = vt
        .query_scrollback(tref, ScrollbackAnchor::BeforeLineId(first_id1), 8, true)
        .unwrap();
    match restored_page {
        Message::ScrollbackPage {
            history_epoch,
            first_line_id,
            rows,
            flags,
            ..
        } => {
            assert_eq!(history_epoch, epoch1);
            assert_eq!(first_line_id, first_id2);
            assert_eq!(rows, rows2);
            assert!(!flags.is_alt_screen_active());
        }
        other => panic!("expected restored ScrollbackPage, got {other:?}"),
    }

    // Resize columns (20 -> 10): triggers reflow and increments history_epoch!
    vt.resize(10, 5, 0, 0).unwrap();
    let reflow_page = vt
        .query_scrollback(tref, ScrollbackAnchor::OffsetFromBottom(0), 64, true)
        .unwrap();
    match reflow_page {
        Message::ScrollbackPage {
            history_epoch,
            cols,
            rows,
            ..
        } => {
            assert!(
                history_epoch > epoch1,
                "reflow should increment history_epoch"
            );
            assert_eq!(cols, 10);
            assert!(!rows.is_empty());
            assert!(rows.iter().all(|r| r.cells.len() == 10));
        }
        other => panic!("expected reflowed ScrollbackPage, got {other:?}"),
    }
}

#[test]
fn vt_scrollback_bounded_truncation_metadata_and_evicted_anchor() {
    // Small byte & line limit so libghostty-vt prunes oldest pages deterministically
    let mut vt = VtEngine::with_scrollback_limits(40, 4, 32 * 1024, Some(40)).unwrap();
    let tref = TerminalRef::new(99, 1);

    // Emit enough lines to exceed multiple ghostty pages and trigger pruning
    let mut burst = String::new();
    for i in 0..3500 {
        burst.push_str(&format!("HIST-LINE-{i:05}-PADDING-DATA-0123456789\r\n"));
        if i % 250 == 249 {
            vt.feed(burst.as_bytes()).unwrap();
            burst.clear();
        }
    }
    if !burst.is_empty() {
        vt.feed(burst.as_bytes()).unwrap();
    }

    let page = vt
        .query_scrollback(tref, ScrollbackAnchor::OffsetFromBottom(0), 16, true)
        .unwrap();
    let earliest = match page {
        Message::ScrollbackPage {
            earliest_line_id,
            truncated_lines,
            flags,
            rows,
            ..
        } => {
            assert!(
                truncated_lines > 0,
                "expected truncated_lines > 0 after exceeding scrollback bound"
            );
            assert!(
                earliest_line_id > 1,
                "expected earliest_line_id > 1, got {earliest_line_id}"
            );
            assert!(flags.is_history_truncated());
            assert!(!flags.is_anchor_evicted());
            assert!(!rows.is_empty());
            earliest_line_id
        }
        other => panic!("expected ScrollbackPage, got {other:?}"),
    };

    // Querying an anchor strictly older than `earliest_line_id` reports ANCHOR_EVICTED explicitly!
    let evicted_before = vt
        .query_scrollback(tref, ScrollbackAnchor::BeforeLineId(1), 10, true)
        .unwrap();
    match evicted_before {
        Message::ScrollbackPage {
            flags,
            rows,
            first_line_id,
            ..
        } => {
            assert!(flags.is_history_truncated());
            assert!(flags.is_anchor_evicted());
            assert!(rows.is_empty());
            assert_eq!(first_line_id, 0);
        }
        other => panic!("expected evicted ScrollbackPage, got {other:?}"),
    }

    let evicted_from = vt
        .query_scrollback(tref, ScrollbackAnchor::FromLineId(1), 10, true)
        .unwrap();
    match evicted_from {
        Message::ScrollbackPage {
            flags,
            rows,
            first_line_id,
            ..
        } => {
            assert!(flags.is_history_truncated());
            assert!(flags.is_anchor_evicted());
            assert!(!rows.is_empty());
            assert_eq!(first_line_id, earliest);
        }
        other => panic!("expected evicted FromLineId ScrollbackPage, got {other:?}"),
    }
}

#[test]
fn vt_ordered_events_bell_osc8_osc9_4_osc52_mouse_and_focus() {
    let mut vt = VtEngine::new(40, 6).unwrap();
    let tref = TerminalRef::new(7, 1);

    // 1. Bell + OSC 9;4 progress states + OSC 52 clipboard (base64("hello") = "aGVsbG8=")
    let out = vt
        .feed(
            concat!(
                "\x07",
                "\x1b]9;4;1;42\x07",
                "\x1b]9;4;4;70\x07",
                "\x1b]9;4;2;99\x07",
                "\x1b]9;4;3;0\x07",
                "\x1b]9;4;0;0\x07",
                "\x1b]52;c;aGVsbG8=\x07",
                "\x1b]52;p;cHJpbWFyeQ==\x07",
                "\x1b]52;c;\x07",
            )
            .as_bytes(),
        )
        .unwrap();

    assert_eq!(
        out.events,
        vec![
            TerminalEvent::Bell,
            TerminalEvent::Progress {
                state: ProgressState::Normal,
                percent: 42,
            },
            TerminalEvent::Progress {
                state: ProgressState::Paused,
                percent: 70,
            },
            TerminalEvent::Progress {
                state: ProgressState::Error,
                percent: 99,
            },
            TerminalEvent::Progress {
                state: ProgressState::Indeterminate,
                percent: 0,
            },
            TerminalEvent::Progress {
                state: ProgressState::Hidden,
                percent: 0,
            },
            TerminalEvent::ClipboardSet {
                target: ClipboardTarget::Clipboard,
                data: b"hello".to_vec(),
            },
            TerminalEvent::ClipboardSet {
                target: ClipboardTarget::Primary,
                data: b"primary".to_vec(),
            },
            TerminalEvent::ClipboardSet {
                target: ClipboardTarget::Clipboard,
                data: Vec::new(),
            },
        ]
    );

    // 2. OSC 8 hyperlinks split across two feed() chunks (with id= param and without)
    let out_a = vt.feed(b"\x1b]8;id=repo;https://github.com/").unwrap();
    assert!(out_a.events.is_empty());
    let out_b = vt
        .feed(b"shllai/hexomux\x1b\\Click\x1b]8;;\x1b\\ plain\r\n")
        .unwrap();
    assert_eq!(
        out_b.events,
        vec![TerminalEvent::HyperlinkDefine {
            hyperlink_id: 1,
            uri: "https://github.com/shllai/hexomux".into(),
            id_param: Some("repo".into()),
        }]
    );
    // Cells 0..5 ("Click") carry hyperlink_id == 1; cell 6 ("p") has 0
    let row0 = vt.grid().decode_row(0).unwrap();
    for cell in row0.cells.iter().take(5) {
        assert_eq!(cell.style.hyperlink_id, 1);
    }
    assert_eq!(row0.cells[6].style.hyperlink_id, 0);

    // Scroll that hyperlinked line into scrollback and verify scrollback preserves hyperlink_id
    // when include_hyperlinks = true and strips it to 0 when include_hyperlinks = false!
    for _ in 0..8 {
        vt.feed(b"spacer\r\n").unwrap();
    }
    let sb_with = vt
        .query_scrollback(tref, ScrollbackAnchor::FromLineId(1), 4, true)
        .unwrap();
    if let Message::ScrollbackPage { rows, .. } = sb_with {
        assert_eq!(rows[0].cells[0].style.hyperlink_id, 1);
    } else {
        panic!("expected ScrollbackPage");
    }
    let sb_without = vt
        .query_scrollback(tref, ScrollbackAnchor::FromLineId(1), 4, false)
        .unwrap();
    if let Message::ScrollbackPage { rows, .. } = sb_without {
        assert_eq!(rows[0].cells[0].style.hyperlink_id, 0);
    } else {
        panic!("expected ScrollbackPage");
    }

    // 3. OSC 52 clipboard read query (`?`) must NOT emit ClipboardSet or leak host clipboard
    let q_out = vt.feed(b"\x1b]52;c;?\x07").unwrap();
    assert!(q_out.events.is_empty());
    assert!(q_out.pty_replies.is_empty());

    // 4. MouseModeChanged events emitted strictly on transitions
    let m1 = vt.feed(b"\x1b[?1002h\x1b[?1006h").unwrap();
    assert_eq!(
        m1.events,
        vec![TerminalEvent::MouseModeChanged {
            tracking: MouseTrackingMode::ButtonEvent,
            sgr_encoding: true,
        }]
    );
    // Re-sending same mode emits NO duplicate event
    let m2 = vt.feed(b"\x1b[?1002h\x1b[?1006h").unwrap();
    assert!(m2.events.is_empty());
    // Disabling mouse reporting emits MouseModeChanged(Off)
    let m3 = vt.feed(b"\x1b[?1002l\x1b[?1006l").unwrap();
    assert_eq!(
        m3.events,
        vec![TerminalEvent::MouseModeChanged {
            tracking: MouseTrackingMode::Off,
            sgr_encoding: false,
        }]
    );
}

#[test]
fn vt_kitty_keyboard_mouse_focus_and_large_paste() {
    let mut vt = VtEngine::new(80, 24).unwrap();

    // Mouse off -> produces 0 bytes
    assert!(vt
        .encode_mouse(
            MouseEventKind::Press,
            MouseButton::Left,
            5,
            3,
            Modifiers::NONE
        )
        .unwrap()
        .is_empty());

    // Enable AnyEvent + SGR mouse (1003 + 1006)
    vt.feed(b"\x1b[?1003h\x1b[?1006h").unwrap();
    assert_eq!(
        vt.encode_mouse(
            MouseEventKind::Press,
            MouseButton::Left,
            5,
            3,
            Modifiers::NONE
        )
        .unwrap(),
        b"\x1b[<0;6;4M"
    );
    assert_eq!(
        vt.encode_mouse(
            MouseEventKind::Release,
            MouseButton::Left,
            5,
            3,
            Modifiers::NONE
        )
        .unwrap(),
        b"\x1b[<0;6;4m"
    );
    assert_eq!(
        vt.encode_mouse(
            MouseEventKind::ScrollUp,
            MouseButton::None,
            10,
            2,
            Modifiers::NONE
        )
        .unwrap(),
        b"\x1b[<64;11;3M"
    );
    assert_eq!(
        vt.encode_mouse(
            MouseEventKind::Move,
            MouseButton::None,
            12,
            7,
            Modifiers::NONE
        )
        .unwrap(),
        b"\x1b[<35;13;8M"
    );

    // Focus reporting off -> 0 PTY bytes, but FocusChanged event emitted on transition
    let (b1, ev1) = vt.encode_focus(true);
    assert!(b1.is_empty());
    assert_eq!(ev1, Some(TerminalEvent::FocusChanged { focused: true }));
    // Duplicate focus(true) -> no duplicate event
    let (b2, ev2) = vt.encode_focus(true);
    assert!(b2.is_empty());
    assert_eq!(ev2, None);

    // Enable DEC mode 1004 focus reporting -> emits CSI O / CSI I
    vt.feed(b"\x1b[?1004h").unwrap();
    let (b3, ev3) = vt.encode_focus(false);
    assert_eq!(b3, b"\x1b[O");
    assert_eq!(ev3, Some(TerminalEvent::FocusChanged { focused: false }));
    let (b4, ev4) = vt.encode_focus(true);
    assert_eq!(b4, b"\x1b[I");
    assert_eq!(ev4, Some(TerminalEvent::FocusChanged { focused: true }));

    // Kitty keyboard protocol: push flags 3 (disambiguate + report event types)
    vt.feed(b"\x1b[>3u").unwrap();
    assert_ne!(vt.grid().modes.0 & TerminalModes::KITTY_KEYBOARD_ACTIVE, 0);

    // With CAP_KITTY_KEYBOARD negotiated (allow_kitty_keyboard = true)
    assert_eq!(
        vt.encode_key(KeyCode::Escape, Modifiers::NONE, KeyEventKind::Press, true)
            .unwrap(),
        b"\x1b[27u"
    );
    assert_eq!(
        vt.encode_key(
            KeyCode::Char('a'),
            Modifiers(Modifiers::CTRL | Modifiers::SHIFT),
            KeyEventKind::Press,
            true,
        )
        .unwrap(),
        b"\x1b[97;6u"
    );
    assert_eq!(
        vt.encode_key(
            KeyCode::Char('a'),
            Modifiers::NONE,
            KeyEventKind::Release,
            true
        )
        .unwrap(),
        b"\x1b[97;1:3u"
    );

    // Clean downgrade when CAP_KITTY_KEYBOARD was NOT negotiated (allow_kitty_keyboard = false)
    assert_eq!(
        vt.encode_key(KeyCode::Escape, Modifiers::NONE, KeyEventKind::Press, false)
            .unwrap(),
        b"\x1b"
    );
    assert_eq!(
        vt.encode_key(
            KeyCode::Char('c'),
            Modifiers(Modifiers::CTRL),
            KeyEventKind::Press,
            false,
        )
        .unwrap(),
        b"\x03"
    );
    assert!(vt
        .encode_key(
            KeyCode::Char('a'),
            Modifiers::NONE,
            KeyEventKind::Release,
            false,
        )
        .unwrap()
        .is_empty());

    // Large 256 KiB bracketed paste with embedded breakout sequences sanitized
    vt.feed(b"\x1b[?2004h").unwrap();
    let mut big = vec![b'Z'; MAX_PASTE_LEN];
    big[100..106].copy_from_slice(b"\x1b[201~");
    big[50_000..50_006].copy_from_slice(b"\x1b[200~");
    let framed = vt.format_paste(&big);
    assert!(framed.starts_with(b"\x1b[200~"));
    assert!(framed.ends_with(b"\x1b[201~"));
    let inner = &framed[6..framed.len() - 6];
    assert_eq!(inner.len(), MAX_PASTE_LEN - 12);
    assert!(!inner
        .windows(6)
        .any(|w| w == b"\x1b[201~" || w == b"\x1b[200~"));
}

#[test]
fn daemon_uds_resync_no_replay_and_capability_downgrade_matrix() {
    let dir =
        std::env::temp_dir().join(format!("hexomux-daemon-shl83-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let sock = dir.join("hexomux.sock");

    let mut cfg = DaemonConfig::new(&sock);
    cfg.default_fps = 120;
    cfg.scrollback_limits = ScrollbackLimits {
        max_bytes: 64 * 1024,
        max_lines: Some(60),
    };
    let daemon = spawn_daemon(cfg).unwrap();

    let connect_caps = |caps: Capabilities,
                        max_frame: u32|
     -> (FramedConn<std::os::unix::net::UnixStream>, Capabilities) {
        let stream = connect_unix_stream(&sock).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut conn = FramedConn::new(stream);
        conn.set_max_frame_payload(max_frame);
        conn.send_message(
            1,
            &Message::Hello {
                client_min_version: PROTOCOL_VERSION_V1,
                client_max_version: PROTOCOL_VERSION_V1,
                capabilities: caps,
                max_frame_payload_len: max_frame,
                client_name: "daemon-shl83-test".into(),
            },
        )
        .unwrap();
        let (_, welcome) = conn.recv_message().unwrap();
        match welcome {
            Message::Welcome {
                negotiated_capabilities,
                max_frame_payload_len,
                ..
            } => {
                conn.set_max_frame_payload(max_frame_payload_len);
                (conn, negotiated_capabilities)
            }
            other => panic!("expected WELCOME, got {other:?}"),
        }
    };

    // 1. Unknown future capability bits are cleanly masked out during negotiation
    let (mut future_conn, future_caps) = connect_caps(
        Capabilities(Capabilities::EVENTS_BELL.0 | (1u64 << 55) | (1u64 << 63)),
        DEFAULT_MAX_FRAME_PAYLOAD_LEN,
    );
    assert_eq!(future_caps, Capabilities::EVENTS_BELL);
    future_conn
        .send_message(
            2,
            &Message::Ping {
                nonce: 77,
                timestamp_us: 1,
            },
        )
        .unwrap();
    assert!(matches!(
        future_conn.recv_message().unwrap().1,
        Message::Pong { nonce: 77, .. }
    ));
    drop(future_conn);

    // 2. Client with Capabilities::NONE: gated opcodes & fragmented frames rejected cleanly
    let (mut none_conn, none_caps) = connect_caps(Capabilities::NONE, MIN_FRAME_PAYLOAD_LEN);
    assert_eq!(none_caps, Capabilities::NONE);
    let dummy_ref = TerminalRef::new(999, 1);
    for (req_id, msg) in [
        (
            2u32,
            Message::ScrollbackGet {
                terminal_ref: dummy_ref,
                anchor: ScrollbackAnchor::OffsetFromBottom(0),
                limit: 10,
            },
        ),
        (
            3u32,
            Message::InputMouse {
                terminal_ref: dummy_ref,
                kind: MouseEventKind::Press,
                button: MouseButton::Left,
                col: 0,
                row: 0,
                modifiers: Modifiers::NONE,
            },
        ),
        (
            4u32,
            Message::InputFocus {
                terminal_ref: dummy_ref,
                focused: true,
            },
        ),
    ] {
        none_conn.send_message(req_id, &msg).unwrap();
        let (rid, resp) = none_conn.recv_message().unwrap();
        assert_eq!(rid, req_id);
        assert!(matches!(
            resp,
            Message::Error {
                code: ErrorCode::CapabilityNotNegotiated,
                ..
            }
        ));
    }
    // Send a fragmented frame without CAP_FRAGMENTATION -> rejected with CapabilityNotNegotiated
    let big_raw = Message::InputRaw {
        terminal_ref: dummy_ref,
        bytes: vec![b'A'; (MIN_FRAME_PAYLOAD_LEN as usize) + 256],
    };
    let frag_frames = big_raw.to_frames(5, MIN_FRAME_PAYLOAD_LEN, 99).unwrap();
    assert!(frag_frames.len() >= 2);
    hexomux_proto::write_frame(
        none_conn.stream_mut(),
        &frag_frames[0],
        MIN_FRAME_PAYLOAD_LEN,
    )
    .unwrap();
    let (rid, resp) = none_conn.recv_message().unwrap();
    assert_eq!(rid, 5);
    assert!(matches!(
        resp,
        Message::Error {
            code: ErrorCode::CapabilityNotNegotiated,
            ..
        }
    ));
    // Connection remains alive and responsive after rejections
    none_conn
        .send_message(
            6,
            &Message::Ping {
                nonce: 88,
                timestamp_us: 2,
            },
        )
        .unwrap();
    assert!(matches!(
        none_conn.recv_message().unwrap().1,
        Message::Pong { nonce: 88, .. }
    ));
    drop(none_conn);

    // 3. Spawn a live shell terminal; attach FULL client + PARTIAL downgrade observer + NO-EVENTS observer
    let (mut owner, owner_caps) = connect_caps(Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN);
    assert_eq!(owner_caps, Capabilities::ALL_V1);

    owner
        .send_message(
            2,
            &Message::TerminalCreate {
                cols: 60,
                rows: 10,
                argv: vec!["/bin/sh".into()],
                cwd: Some(dir.to_string_lossy().into_owned()),
                env: vec![("PS1".into(), "SH$ ".into())],
            },
        )
        .unwrap();
    let tref = match owner.recv_message().unwrap().1 {
        Message::TerminalCreateResponse { info } => info.terminal_ref,
        other => panic!("expected TerminalCreateResponse, got {other:?}"),
    };

    // Owner subscribes interactively WITH INCLUDE_EVENTS
    owner
        .send_message(
            3,
            &Message::Subscribe {
                terminal_id: tref.terminal_id,
                incarnation: Some(tref.incarnation),
                priority: SubscriptionPriority::High,
                max_fps: 120,
                flags: SubscribeFlags(
                    SubscribeFlags::REQUEST_INITIAL_SNAPSHOT | SubscribeFlags::INCLUDE_EVENTS,
                ),
            },
        )
        .unwrap();
    let mut got_sub = false;
    let mut got_snap = false;
    let mut last_seq = 0u64;
    while !(got_sub && got_snap) {
        let (rid, m) = owner.recv_message().unwrap();
        if rid == 3 {
            assert!(matches!(m, Message::SubscribeResponse { .. }));
            got_sub = true;
        } else if let Message::GridSnapshot { frame_seq, .. } = m {
            last_seq = frame_seq;
            got_snap = true;
        }
    }

    // Partial observer: ONLY Bell + Progress (NO Hyperlinks, NO Clipboard, NO Kitty, NO Mouse, NO Focus)
    let (mut partial_obs, _) = connect_caps(
        Capabilities::EVENTS_BELL.union(Capabilities::EVENTS_PROGRESS),
        DEFAULT_MAX_FRAME_PAYLOAD_LEN,
    );
    partial_obs
        .send_message(
            2,
            &Message::Subscribe {
                terminal_id: tref.terminal_id,
                incarnation: Some(tref.incarnation),
                priority: SubscriptionPriority::Normal,
                max_fps: 120,
                flags: SubscribeFlags(
                    SubscribeFlags::REQUEST_INITIAL_SNAPSHOT
                        | SubscribeFlags::INCLUDE_EVENTS
                        | SubscribeFlags::READ_ONLY,
                ),
            },
        )
        .unwrap();
    let mut p_sub = false;
    let mut p_snap = false;
    while !(p_sub && p_snap) {
        let (rid, m) = partial_obs.recv_message().unwrap();
        if rid == 2 {
            p_sub = true;
        } else if matches!(m, Message::GridSnapshot { .. }) {
            p_snap = true;
        }
    }

    // No-events observer: ALL_V1 negotiated, but SubscribeFlags lacks INCLUDE_EVENTS
    let (mut quiet_obs, _) = connect_caps(Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN);
    quiet_obs
        .send_message(
            2,
            &Message::Subscribe {
                terminal_id: tref.terminal_id,
                incarnation: Some(tref.incarnation),
                priority: SubscriptionPriority::Normal,
                max_fps: 120,
                flags: SubscribeFlags(
                    SubscribeFlags::REQUEST_INITIAL_SNAPSHOT | SubscribeFlags::READ_ONLY,
                ),
            },
        )
        .unwrap();
    let mut q_sub = false;
    let mut q_snap = false;
    while !(q_sub && q_snap) {
        let (rid, m) = quiet_obs.recv_message().unwrap();
        if rid == 2 {
            q_sub = true;
        } else if matches!(m, Message::GridSnapshot { .. }) {
            q_snap = true;
        }
    }

    // Negative ownership check: read-only observer rejected on INPUT_MOUSE & INPUT_FOCUS
    quiet_obs
        .send_message(
            3,
            &Message::InputMouse {
                terminal_ref: tref,
                kind: MouseEventKind::Press,
                button: MouseButton::Left,
                col: 1,
                row: 1,
                modifiers: Modifiers::NONE,
            },
        )
        .unwrap();
    loop {
        let (rid, m) = quiet_obs.recv_message().unwrap();
        if rid == 3 {
            assert!(matches!(
                m,
                Message::Error {
                    code: ErrorCode::ReadOnly,
                    ..
                }
            ));
            break;
        }
    }
    quiet_obs
        .send_message(
            4,
            &Message::InputFocus {
                terminal_ref: tref,
                focused: true,
            },
        )
        .unwrap();
    loop {
        let (rid, m) = quiet_obs.recv_message().unwrap();
        if rid == 4 {
            assert!(matches!(
                m,
                Message::Error {
                    code: ErrorCode::ReadOnly,
                    ..
                }
            ));
            break;
        }
    }

    // Emit Bell + OSC 9;4 + OSC 52 + OSC 8 hyperlink + Kitty keyboard + Mouse mode from shell
    let cmd = "printf '\\007\\033]9;4;1;55\\007\\033]52;c;b2s=\\007\\033]8;id=lk;https://example.org\\033\\\\LINK\\033]8;;\\033\\\\\\033[>1u\\033[?1002h\\033[?1006hDONE_EV\\n'\n";
    owner
        .send_message(
            4,
            &Message::InputText {
                terminal_ref: tref,
                text: cmd.into(),
            },
        )
        .unwrap();

    // Collect owner events until all 5 expected one-shot events arrive
    let mut owner_events: Vec<(u64, TerminalEvent)> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut got_input_ok = false;
    while Instant::now() < deadline && (!got_input_ok || owner_events.len() < 5) {
        owner
            .stream_mut()
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        match owner.recv_message() {
            Ok((4, Message::Ok)) => got_input_ok = true,
            Ok((
                _,
                Message::TerminalEvent {
                    event_seq, event, ..
                },
            )) => {
                owner_events.push((event_seq, event));
            }
            Ok((_, Message::GridUpdate { frame_seq, .. }))
            | Ok((_, Message::GridSnapshot { frame_seq, .. })) => {
                last_seq = frame_seq;
            }
            Ok(_) => {}
            Err(_) => {}
        }
    }
    assert!(got_input_ok);
    assert!(
        owner_events.len() >= 5,
        "expected >= 5 ordered events on owner, got {owner_events:?}"
    );
    for pair in owner_events.windows(2) {
        assert!(
            pair[0].0 < pair[1].0,
            "event_seq must be strictly monotonic"
        );
    }
    assert!(owner_events
        .iter()
        .any(|(_, e)| matches!(e, TerminalEvent::Bell)));
    assert!(owner_events.iter().any(|(_, e)| matches!(
        e,
        TerminalEvent::Progress {
            state: ProgressState::Normal,
            percent: 55
        }
    )));
    assert!(owner_events.iter().any(|(_, e)| matches!(
        e,
        TerminalEvent::ClipboardSet {
            target: ClipboardTarget::Clipboard,
            data
        } if data == b"ok"
    )));
    assert!(owner_events.iter().any(|(_, e)| matches!(
        e,
        TerminalEvent::HyperlinkDefine { uri, id_param, .. }
            if uri == "https://example.org" && id_param.as_deref() == Some("lk")
    )));
    assert!(owner_events.iter().any(|(_, e)| matches!(
        e,
        TerminalEvent::MouseModeChanged {
            tracking: MouseTrackingMode::ButtonEvent,
            sgr_encoding: true
        }
    )));

    // CRITICAL INVARIANT: RESYNC MUST NEVER REPLAY ANY ONE-SHOT SIDE EFFECTS!
    let pre_resync_max_event_seq = owner_events.last().unwrap().0;
    owner
        .send_message(
            5,
            &Message::Resync {
                terminal_ref: tref,
                last_seen_seq: last_seq,
            },
        )
        .unwrap();
    let mut got_resync_ok = false;
    let mut got_resync_snap = false;
    let mut replayed_events = Vec::new();
    let r_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < r_deadline && !(got_resync_ok && got_resync_snap) {
        owner
            .stream_mut()
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        if let Ok((rid, msg)) = owner.recv_message() {
            match (rid, msg) {
                (5, Message::Ok) => got_resync_ok = true,
                (0, Message::GridSnapshot { .. }) => got_resync_snap = true,
                (
                    0,
                    Message::TerminalEvent {
                        event_seq, event, ..
                    },
                ) => {
                    replayed_events.push((event_seq, event));
                }
                _ => {}
            }
        }
    }
    assert!(got_resync_ok && got_resync_snap);
    // Drain briefly to ensure no straggling replayed events arrive
    owner
        .stream_mut()
        .set_read_timeout(Some(Duration::from_millis(150)))
        .unwrap();
    while let Ok((_, msg)) = owner.recv_message() {
        if let Message::TerminalEvent {
            event_seq, event, ..
        } = msg
        {
            replayed_events.push((event_seq, event));
        }
    }
    assert!(
        replayed_events.is_empty(),
        "RESYNC must NEVER replay one-shot events, got {replayed_events:?}"
    );

    // Trigger one MORE bell after RESYNC and verify it arrives cleanly with event_seq > pre_resync_max_event_seq
    owner
        .send_message(
            6,
            &Message::InputText {
                terminal_ref: tref,
                text: "printf '\\007'\n".into(),
            },
        )
        .unwrap();
    let mut post_resync_bell = None;
    let post_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < post_deadline && post_resync_bell.is_none() {
        owner
            .stream_mut()
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        if let Ok((
            _,
            Message::TerminalEvent {
                event_seq,
                event: TerminalEvent::Bell,
                ..
            },
        )) = owner.recv_message()
        {
            post_resync_bell = Some(event_seq);
        }
    }
    let bell_seq = post_resync_bell.expect("post-RESYNC bell should arrive");
    assert!(bell_seq > pre_resync_max_event_seq);

    // Check partial_obs: ONLY Bell & Progress received; ZERO Clipboard/Hyperlink/Mouse events;
    // AND grid frames have hyperlink_id == 0 and KITTY_KEYBOARD_ACTIVE == 0!
    partial_obs
        .stream_mut()
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let mut partial_events = Vec::new();
    while let Ok((_, msg)) = partial_obs.recv_message() {
        match msg {
            Message::TerminalEvent {
                event_seq, event, ..
            } => {
                assert!(
                    matches!(event, TerminalEvent::Bell | TerminalEvent::Progress { .. }),
                    "partial observer received unnegotiated event: {event:?}"
                );
                partial_events.push((event_seq, event));
            }
            Message::GridSnapshot {
                modes, rows_data, ..
            } => {
                assert_eq!(modes.0 & TerminalModes::KITTY_KEYBOARD_ACTIVE, 0);
                for row in rows_data {
                    assert!(row.cells.iter().all(|c| c.style.hyperlink_id == 0));
                }
            }
            Message::GridUpdate {
                modes, dirty_rows, ..
            } => {
                assert_eq!(modes.0 & TerminalModes::KITTY_KEYBOARD_ACTIVE, 0);
                for dr in dirty_rows {
                    assert!(dr.row.cells.iter().all(|c| c.style.hyperlink_id == 0));
                }
            }
            _ => {}
        }
    }
    assert!(partial_events.len() >= 2);
    for pair in partial_events.windows(2) {
        assert!(pair[0].0 < pair[1].0);
    }

    // Check quiet_obs (no INCLUDE_EVENTS): received ZERO TerminalEvent messages!
    quiet_obs
        .stream_mut()
        .set_read_timeout(Some(Duration::from_millis(150)))
        .unwrap();
    while let Ok((_, msg)) = quiet_obs.recv_message() {
        assert!(
            !matches!(msg, Message::TerminalEvent { .. }),
            "observer without INCLUDE_EVENTS must never receive TerminalEvent"
        );
    }

    // Negative ScrollbackGet: stale incarnation & unknown terminal
    owner
        .stream_mut()
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    owner
        .send_message(
            7,
            &Message::ScrollbackGet {
                terminal_ref: TerminalRef {
                    terminal_id: tref.terminal_id,
                    incarnation: Incarnation(tref.incarnation.0 + 99),
                },
                anchor: ScrollbackAnchor::OffsetFromBottom(0),
                limit: 10,
            },
        )
        .unwrap();
    loop {
        let (rid, msg) = owner.recv_message().unwrap();
        if rid == 7 {
            assert!(matches!(
                msg,
                Message::Error {
                    code: ErrorCode::IncarnationMismatch,
                    ..
                }
            ));
            break;
        }
    }
    owner
        .send_message(
            8,
            &Message::ScrollbackGet {
                terminal_ref: TerminalRef {
                    terminal_id: TerminalId(999_999),
                    incarnation: Incarnation(1),
                },
                anchor: ScrollbackAnchor::OffsetFromBottom(0),
                limit: 10,
            },
        )
        .unwrap();
    loop {
        let (rid, msg) = owner.recv_message().unwrap();
        if rid == 8 {
            assert!(matches!(
                msg,
                Message::Error {
                    code: ErrorCode::TerminalNotFound,
                    ..
                }
            ));
            break;
        }
    }

    // Clean teardown
    owner
        .send_message(
            9,
            &Message::TerminalClose {
                terminal_ref: tref,
                force: true,
            },
        )
        .unwrap();
    loop {
        let (rid, msg) = owner.recv_message().unwrap();
        if rid == 9 {
            assert_eq!(msg, Message::Ok);
            break;
        }
    }

    drop(owner);
    drop(partial_obs);
    drop(quiet_obs);
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn staging_budget_enforces_per_client_and_total_bounds_and_releases_on_drop() {
    let cfg = BackpressureConfig {
        per_client_staging_limit_bytes: 64 * 1024,
        total_staging_limit_bytes: 100 * 1024,
        ..BackpressureConfig::default()
    };
    let budget = Arc::new(StagingBudget::new(&cfg));
    let c1 = Arc::new(AtomicUsize::new(0));
    let c2 = Arc::new(AtomicUsize::new(0));

    let l1 = budget.try_acquire(&c1, 48 * 1024).unwrap();
    assert_eq!(l1.bytes(), 48 * 1024);
    // Exceeds per-client 64 KiB cap -> rejected without mutating counters
    assert!(budget.try_acquire(&c1, 20 * 1024).is_none());
    assert_eq!(budget.current_total_bytes(), 48 * 1024);

    // Client 2 acquires 48 KiB -> total 96 KiB <= 100 KiB
    let l2 = budget.try_acquire(&c2, 48 * 1024).unwrap();
    // Client 2 requesting 8 KiB more would exceed global 100 KiB cap -> rejected and rolled back
    assert!(budget.try_acquire(&c2, 8 * 1024).is_none());
    assert_eq!(budget.current_total_bytes(), 96 * 1024);

    let snap = budget.snapshot();
    assert_eq!(snap.peak_per_client_staging_bytes, 48 * 1024);
    assert_eq!(snap.peak_total_staging_bytes, 96 * 1024);

    // OutboundStager consumes & releases leases accurately
    drop(l1);
    drop(l2);
    assert_eq!(budget.current_total_bytes(), 0);

    let mut stager = OutboundStager::new(Arc::clone(&budget), Arc::clone(&c1));
    assert!(stager.try_push(vec![0u8; 32 * 1024]).is_ok());
    assert_eq!(stager.buffered_bytes(), 32 * 1024);
    assert!(stager.try_push(vec![0u8; 40 * 1024]).is_err());
    stager.consume(32 * 1024);
    assert!(stager.is_empty());
    assert_eq!(budget.current_total_bytes(), 0);
}

fn send_wire_msg(stream: &mut UnixStream, req_id: u32, msg: &Message) {
    let frames = msg
        .to_frames(req_id, DEFAULT_MAX_FRAME_PAYLOAD_LEN, req_id.max(1))
        .unwrap();
    for frame in frames {
        let hdr = frame.header.encode();
        stream.write_all(&hdr).unwrap();
        if !frame.payload.is_empty() {
            stream.write_all(&frame.payload).unwrap();
        }
    }
    stream.flush().unwrap();
}

fn recv_wire_msg(
    stream: &mut UnixStream,
    reassembler: &mut FragmentReassembler,
) -> std::io::Result<(u32, Message)> {
    loop {
        let mut hdr_bytes = [0u8; FRAME_HEADER_LEN];
        stream.read_exact(&mut hdr_bytes)?;
        let header = FrameHeader::decode(&hdr_bytes, DEFAULT_MAX_FRAME_PAYLOAD_LEN)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        let mut payload = vec![0u8; header.payload_len as usize];
        if !payload.is_empty() {
            stream.read_exact(&mut payload)?;
        }
        let frame = Frame { header, payload };
        if let Some(reassembled) = reassembler
            .push(frame)
            .map_err(|e| std::io::Error::other(e.to_string()))?
        {
            return Message::from_reassembled(&reassembled)
                .map_err(|e| std::io::Error::other(e.to_string()));
        }
    }
}

fn connect_and_hello(sock_path: &std::path::Path, name: &str) -> (UnixStream, FragmentReassembler) {
    let mut stream = UnixStream::connect(sock_path).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    send_wire_msg(
        &mut stream,
        1,
        &Message::Hello {
            client_min_version: PROTOCOL_VERSION_V1,
            client_max_version: PROTOCOL_VERSION_V1,
            capabilities: Capabilities::ALL_V1,
            max_frame_payload_len: DEFAULT_MAX_FRAME_PAYLOAD_LEN,
            client_name: name.into(),
        },
    );
    let mut reasm = FragmentReassembler::new();
    let (rid, msg) = recv_wire_msg(&mut stream, &mut reasm).unwrap();
    assert_eq!(rid, 1);
    assert!(matches!(msg, Message::Welcome { .. }));
    (stream, reasm)
}

#[test]
fn stalled_reader_disconnected_cleanly_while_healthy_focused_client_stays_responsive() {
    let dir = std::env::temp_dir().join(format!("hexomux-stall-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let sock_path = dir.join("hexomux.sock");

    let mut cfg = DaemonConfig::new(&sock_path);
    cfg.num_shards = 2;
    cfg.backpressure = BackpressureConfig {
        per_client_staging_limit_bytes: 64 * 1024,
        total_staging_limit_bytes: 256 * 1024,
        per_client_event_queue_limit: 64,
        stalled_writer_timeout: Duration::from_millis(350),
        laggard_resync_seq_gap: 16,
        socket_send_buffer_bytes: 8 * 1024,
    };

    let daemon = spawn_daemon(cfg).unwrap();

    // 1. Healthy client creates a focused interactive echo terminal + a noisy flooding terminal.
    let (mut healthy, mut h_reasm) = connect_and_hello(&sock_path, "healthy");
    send_wire_msg(
        &mut healthy,
        2,
        &Message::TerminalCreate {
            cols: 80,
            rows: 24,
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                "stty -echo; while IFS= read -r line; do printf 'ACK:%s\\r\\n' \"$line\"; done"
                    .into(),
            ],
            cwd: Some("/tmp".into()),
            env: vec![],
        },
    );
    let (_, msg) = recv_wire_msg(&mut healthy, &mut h_reasm).unwrap();
    let focused_ref = match msg {
        Message::TerminalCreateResponse { info } => info.terminal_ref,
        other => panic!("expected TerminalCreateResponse, got {other:?}"),
    };

    send_wire_msg(
        &mut healthy,
        3,
        &Message::TerminalCreate {
            cols: 80,
            rows: 24,
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                "i=0; while [ $i -lt 5000 ]; do printf 'FLOOD_%06d_XXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX\\r\\n' $i; i=$((i+1)); done".into(),
            ],
            cwd: Some("/tmp".into()),
            env: vec![],
        },
    );
    let (_, msg) = recv_wire_msg(&mut healthy, &mut h_reasm).unwrap();
    let flood_ref = match msg {
        Message::TerminalCreateResponse { info } => info.terminal_ref,
        other => panic!("expected TerminalCreateResponse, got {other:?}"),
    };

    // Healthy client subscribes High to focused terminal only.
    send_wire_msg(
        &mut healthy,
        4,
        &Message::Subscribe {
            terminal_id: focused_ref.terminal_id,
            incarnation: Some(focused_ref.incarnation),
            priority: SubscriptionPriority::High,
            max_fps: 0,
            flags: SubscribeFlags(SubscribeFlags::REQUEST_INITIAL_SNAPSHOT),
        },
    );
    // Drain SubscribeResponse + initial GridSnapshot
    let mut got_sub = false;
    let mut got_snap = false;
    while !(got_sub && got_snap) {
        let (_, m) = recv_wire_msg(&mut healthy, &mut h_reasm).unwrap();
        match m {
            Message::SubscribeResponse { .. } => got_sub = true,
            Message::GridSnapshot { .. } => got_snap = true,
            _ => {}
        }
    }

    // 2. Stalled client connects, subscribes High to the flooding terminal, then NEVER reads again!
    let (mut stalled, _s_reasm) = connect_and_hello(&sock_path, "stalled");
    send_wire_msg(
        &mut stalled,
        2,
        &Message::Subscribe {
            terminal_id: flood_ref.terminal_id,
            incarnation: Some(flood_ref.incarnation),
            priority: SubscriptionPriority::High,
            max_fps: 0,
            flags: SubscribeFlags(SubscribeFlags::REQUEST_INITIAL_SNAPSHOT),
        },
    );

    // 3. While stalled client is choking its socket, verify healthy client gets rapid PING + focused echo!
    let ping_t0 = Instant::now();
    send_wire_msg(
        &mut healthy,
        10,
        &Message::Ping {
            nonce: 42,
            timestamp_us: 1,
        },
    );
    loop {
        let (rid, m) = recv_wire_msg(&mut healthy, &mut h_reasm).unwrap();
        if rid == 10 && matches!(m, Message::Pong { nonce: 42, .. }) {
            break;
        }
    }
    assert!(
        ping_t0.elapsed() < Duration::from_millis(200),
        "healthy client PING stalled: {:?}",
        ping_t0.elapsed()
    );

    // 4. Wait past stalled_writer_timeout so server disconnects stalled reader and reclaims staging memory.
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        if daemon.metrics_snapshot().stalled_disconnects >= 1 {
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }

    let snap = daemon.metrics_snapshot();
    assert!(
        snap.stalled_disconnects >= 1,
        "expected stalled reader disconnect, got {snap:?}"
    );
    assert!(
        snap.peak_total_staging_bytes <= 256 * 1024,
        "staging peak exceeded configured global bound: {snap:?}"
    );
    assert!(
        snap.peak_per_client_staging_bytes <= 64 * 1024,
        "per-client staging peak exceeded configured bound: {snap:?}"
    );

    drop(stalled);
    drop(healthy);
    // Allow writer teardown to finish releasing any final leases
    let zero_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < zero_deadline
        && daemon.metrics_snapshot().current_total_staging_bytes > 0
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(daemon.metrics_snapshot().current_total_staging_bytes, 0);

    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn idle_subscriptions_emit_zero_spurious_frames_and_paused_resync_preserves_scrollback_and_events()
{
    let dir = std::env::temp_dir().join(format!("hexomux-resync-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let sock_path = dir.join("hexomux.sock");

    let mut cfg = DaemonConfig::new(&sock_path);
    cfg.num_shards = 2;
    cfg.backpressure.laggard_resync_seq_gap = 8;
    let daemon = spawn_daemon(cfg).unwrap();

    let (mut client, mut reasm) = connect_and_hello(&sock_path, "idle-and-resync");

    // 1. Create 16 idle terminals and subscribe to all of them.
    let mut idle_refs = Vec::new();
    for i in 0..16u32 {
        send_wire_msg(
            &mut client,
            100 + i,
            &Message::TerminalCreate {
                cols: 80,
                rows: 24,
                argv: vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()],
                cwd: Some("/tmp".into()),
                env: vec![],
            },
        );
        let (_, m) = recv_wire_msg(&mut client, &mut reasm).unwrap();
        let tref = match m {
            Message::TerminalCreateResponse { info } => info.terminal_ref,
            other => panic!("unexpected {other:?}"),
        };
        idle_refs.push(tref);
        send_wire_msg(
            &mut client,
            200 + i,
            &Message::Subscribe {
                terminal_id: tref.terminal_id,
                incarnation: Some(tref.incarnation),
                priority: SubscriptionPriority::Normal,
                max_fps: 0,
                flags: SubscribeFlags(SubscribeFlags::REQUEST_INITIAL_SNAPSHOT),
            },
        );
        let mut got_r = false;
        let mut got_s = false;
        while !(got_r && got_s) {
            let (_, rm) = recv_wire_msg(&mut client, &mut reasm).unwrap();
            match rm {
                Message::SubscribeResponse { .. } => got_r = true,
                Message::GridSnapshot { .. } => got_s = true,
                _ => {}
            }
        }
    }

    // While all 16 terminals sit idle, zero visual frames should be scheduled/sent.
    let before = daemon.metrics_snapshot();
    std::thread::sleep(Duration::from_millis(200));
    let after = daemon.metrics_snapshot();
    assert_eq!(
        before.high_priority_frames_sent
            + before.normal_priority_frames_sent
            + before.low_priority_frames_sent,
        after.high_priority_frames_sent
            + after.normal_priority_frames_sent
            + after.low_priority_frames_sent,
        "idle daemon must emit zero spurious grid frames"
    );

    // 2. Create a bursting terminal, subscribe Paused, let it scroll 60 lines and exit, then unpause.
    //    Ordered TerminalStateChanged (Exited) MUST arrive, scrollback MUST be preserved (>=30),
    //    and unpausing MUST deliver an atomic GRID_SNAPSHOT with the final line!
    send_wire_msg(
        &mut client,
        500,
        &Message::TerminalCreate {
            cols: 80,
            rows: 24,
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                "sleep 0.15; i=1; while [ $i -le 60 ]; do printf 'LINE_%03d\\r\\n' $i; i=$((i+1)); done; printf 'FINAL_DONE\\r\\n'".into(),
            ],
            cwd: Some("/tmp".into()),
            env: vec![],
        },
    );
    let (_, m) = recv_wire_msg(&mut client, &mut reasm).unwrap();
    let burst_ref = match m {
        Message::TerminalCreateResponse { info } => info.terminal_ref,
        other => panic!("unexpected {other:?}"),
    };

    send_wire_msg(
        &mut client,
        501,
        &Message::Subscribe {
            terminal_id: burst_ref.terminal_id,
            incarnation: Some(burst_ref.incarnation),
            priority: SubscriptionPriority::Paused,
            max_fps: 0,
            flags: SubscribeFlags(SubscribeFlags::REQUEST_INITIAL_SNAPSHOT),
        },
    );

    // Wait for ordered TerminalStateChanged(Exited) even while visually Paused!
    let mut saw_exited = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !saw_exited && Instant::now() < deadline {
        let (_, rm) = recv_wire_msg(&mut client, &mut reasm).unwrap();
        if let Message::TerminalStateChanged {
            terminal_ref,
            state: TerminalState::Exited {
                exit_code: Some(0), ..
            },
        } = rm
        {
            if terminal_ref == burst_ref {
                saw_exited = true;
            }
        }
    }
    assert!(
        saw_exited,
        "ordered TerminalStateChanged(Exited) must be preserved while visual updates are paused"
    );

    // Unpause -> must receive atomic GRID_SNAPSHOT with scrollback_lines >= 30 and FINAL_DONE visible!
    send_wire_msg(
        &mut client,
        502,
        &Message::SetPriority {
            terminal_id: burst_ref.terminal_id,
            priority: SubscriptionPriority::Normal,
            max_fps: 0,
        },
    );
    let mut got_resync_snap = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !got_resync_snap && Instant::now() < deadline {
        let (_, rm) = recv_wire_msg(&mut client, &mut reasm).unwrap();
        if let Message::GridSnapshot {
            terminal_ref,
            scrollback_lines,
            rows_data,
            ..
        } = rm
        {
            if terminal_ref == burst_ref {
                assert!(
                    scrollback_lines >= 30,
                    "scrollback must be preserved across paused visual coalescing, got {scrollback_lines}"
                );
                let text: String = rows_data
                    .iter()
                    .map(|row| {
                        row.cells
                            .iter()
                            .map(|c| match &c.content {
                                CellContent::Char(ch) => *ch,
                                _ => ' ',
                            })
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(
                    text.contains("FINAL_DONE"),
                    "resynced snapshot missing FINAL_DONE: {text}"
                );
                got_resync_snap = true;
            }
        }
    }
    assert!(
        got_resync_snap,
        "expected atomic resync snapshot on unpause"
    );

    drop(client);
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn osc7_parser_handles_file_uris_percent_encoding_and_raw_paths() {
    use crate::proc_info::parse_osc7_cwd;

    assert_eq!(
        parse_osc7_cwd("file://localhost/home/ubuntu/my%20dir/sub"),
        Some("/home/ubuntu/my dir/sub".into())
    );
    assert_eq!(
        parse_osc7_cwd("file:///tmp/plain"),
        Some("/tmp/plain".into())
    );
    assert_eq!(
        parse_osc7_cwd("/var/tmp/raw-path"),
        Some("/var/tmp/raw-path".into())
    );
    assert_eq!(parse_osc7_cwd(""), None);
    assert_eq!(parse_osc7_cwd("https://example.com/foo"), None);
    assert_eq!(parse_osc7_cwd("file://only-host-no-slash"), None);
}

#[test]
fn split_spawn_env_filters_secrets_ephemeral_and_self_identity_from_manifest() {
    use crate::manifest::{is_secret_env_key, split_spawn_env};

    assert!(is_secret_env_key("OPENAI_API_KEY"));
    assert!(is_secret_env_key("GITHUB_TOKEN"));
    assert!(is_secret_env_key("db_password"));
    assert!(is_secret_env_key("AWS_SECRET_ACCESS_KEY"));
    assert!(!is_secret_env_key("RUST_LOG"));
    assert!(!is_secret_env_key("EDITOR"));

    let split = split_spawn_env(
        vec![
            ("HEXOMUX_LABEL_role".into(), "worker".into()),
            ("HEXOMUX_EPHEMERAL_ENV".into(), "ONE_SHOT, TEMP_VAR".into()),
            ("HEXOMUX_TERMINAL_ID".into(), "999".into()),
            ("HEXOMUX_INCARNATION".into(), "5".into()),
            ("HEXOMUX_SOCKET".into(), "/fake.sock".into()),
            ("ONE_SHOT".into(), "ephemeral".into()),
            ("TEMP_VAR".into(), "ephemeral2".into()),
            ("ANTHROPIC_API_KEY".into(), "sk-ant-123".into()),
            ("CUSTOM_PREFIX_A".into(), "drop-me".into()),
            ("KEEP_ME".into(), "yes".into()),
        ],
        &["CUSTOM_PREFIX_*".into()],
    );

    assert_eq!(split.labels.get("role").map(String::as_str), Some("worker"));
    // Child receives ephemeral, secrets, and custom-prefix vars, but NOT meta/self-identity overrides
    assert!(split.child_env.iter().any(|(k, _)| k == "ONE_SHOT"));
    assert!(split
        .child_env
        .iter()
        .any(|(k, _)| k == "ANTHROPIC_API_KEY"));
    assert!(split.child_env.iter().any(|(k, _)| k == "CUSTOM_PREFIX_A"));
    assert!(split.child_env.iter().any(|(k, _)| k == "KEEP_ME"));
    assert!(!split
        .child_env
        .iter()
        .any(|(k, _)| k == "HEXOMUX_EPHEMERAL_ENV" || k == "HEXOMUX_TERMINAL_ID"));

    // Persisted manifest env contains ONLY KEEP_ME!
    assert_eq!(
        split.persisted_env,
        vec![("KEEP_ME".to_string(), "yes".to_string())]
    );

    // Wildcard HEXOMUX_EPHEMERAL_ENV=* excludes all env vars from manifest
    let split_all = split_spawn_env(
        vec![
            ("HEXOMUX_EPHEMERAL_ENV".into(), "*".into()),
            ("KEEP_ME".into(), "only-child".into()),
        ],
        &[],
    );
    assert_eq!(
        split_all.child_env,
        vec![("KEEP_ME".to_string(), "only-child".to_string())]
    );
    assert!(split_all.persisted_env.is_empty());
}

#[test]
fn respawn_propagates_manifest_save_error_instead_of_silently_ignoring() {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!("hexomux-respawn-save-err-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let manifest_dir = dir.join("manifest_dir");
    std::fs::create_dir_all(&manifest_dir).unwrap();
    let sock = dir.join("hexomux.sock");
    let manifest_path = manifest_dir.join("manifest.json");

    let mut cfg = DaemonConfig::new(&sock);
    cfg.manifest_path = Some(manifest_path.clone());
    cfg.num_shards = 1;
    let daemon = spawn_daemon(cfg).unwrap();

    let mut client = connect_unix_stream(&sock).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reasm = FragmentReassembler::new();
    send_wire_msg(
        &mut client,
        1,
        &Message::Hello {
            client_min_version: PROTOCOL_VERSION_V1,
            client_max_version: PROTOCOL_VERSION_V1,
            capabilities: Capabilities::ALL_V1,
            max_frame_payload_len: DEFAULT_MAX_FRAME_PAYLOAD_LEN,
            client_name: "respawn-err-test".into(),
        },
    );
    let (_, _) = recv_wire_msg(&mut client, &mut reasm).unwrap();

    send_wire_msg(
        &mut client,
        2,
        &Message::TerminalCreate {
            cols: 80,
            rows: 24,
            argv: vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()],
            cwd: Some("/tmp".into()),
            env: vec![],
        },
    );
    let (_, create_msg) = recv_wire_msg(&mut client, &mut reasm).unwrap();
    let tref = match create_msg {
        Message::TerminalCreateResponse { info } => info.terminal_ref,
        other => panic!("expected TerminalCreateResponse, got {other:?}"),
    };

    // Make manifest_dir read-only so save_atomic on respawn fails!
    std::fs::set_permissions(&manifest_dir, std::fs::Permissions::from_mode(0o500)).unwrap();

    send_wire_msg(
        &mut client,
        3,
        &Message::TerminalRespawn {
            terminal_ref: tref,
            argv: vec![],
            cwd: None,
            env: vec![],
        },
    );
    let resp = loop {
        let (rid, m) = recv_wire_msg(&mut client, &mut reasm).unwrap();
        if rid == 3 {
            break m;
        }
    };

    // Restore permissions BEFORE asserting so cleanup always succeeds even on failure.
    std::fs::set_permissions(&manifest_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    match resp {
        Message::Error {
            code: ErrorCode::Internal,
            message,
            ..
        } => {
            assert!(
                message.contains("failed to persist manifest"),
                "unexpected error message: {message}"
            );
        }
        other => {
            panic!("expected Error(Internal) when manifest save fails on respawn, got {other:?}")
        }
    }

    drop(client);
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
