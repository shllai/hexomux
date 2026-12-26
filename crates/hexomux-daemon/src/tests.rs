use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;

use hexomux_proto::{
    CellAttrs, CellContent, CellWidth, Color, CursorShape, KeyCode, KeyEventKind, Message,
    Modifiers, ScreenKind, TerminalModes, TerminalRef,
};

use crate::manifest::{split_labels_from_env, Manifest, TerminalDescriptor};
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
    let row1 = &vt.grid().rows_data[1];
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
        .encode_key(KeyCode::Up, Modifiers::NONE, KeyEventKind::Press)
        .unwrap();
    assert_eq!(up, b"\x1b[A");

    // Modified arrows
    let ctrl_up = vt
        .encode_key(KeyCode::Up, Modifiers(Modifiers::CTRL), KeyEventKind::Press)
        .unwrap();
    assert_eq!(ctrl_up, b"\x1b[1;5A");
    let shift_right = vt
        .encode_key(
            KeyCode::Right,
            Modifiers(Modifiers::SHIFT),
            KeyEventKind::Press,
        )
        .unwrap();
    assert_eq!(shift_right, b"\x1b[1;2C");
    let alt_left = vt
        .encode_key(
            KeyCode::Left,
            Modifiers(Modifiers::ALT),
            KeyEventKind::Press,
        )
        .unwrap();
    assert_eq!(alt_left, b"\x1b[1;3D");

    // Ctrl+C, Ctrl+D, Alt+x, Meta+x, Ctrl+Alt+a
    assert_eq!(
        vt.encode_key(
            KeyCode::Char('c'),
            Modifiers(Modifiers::CTRL),
            KeyEventKind::Press
        )
        .unwrap(),
        b"\x03"
    );
    assert_eq!(
        vt.encode_key(
            KeyCode::Char('d'),
            Modifiers(Modifiers::CTRL),
            KeyEventKind::Press
        )
        .unwrap(),
        b"\x04"
    );
    assert_eq!(
        vt.encode_key(
            KeyCode::Char('x'),
            Modifiers(Modifiers::ALT),
            KeyEventKind::Press
        )
        .unwrap(),
        b"\x1bx"
    );
    assert_eq!(
        vt.encode_key(
            KeyCode::Char('x'),
            Modifiers(Modifiers::META),
            KeyEventKind::Press
        )
        .unwrap(),
        b"\x1bx"
    );
    assert_eq!(
        vt.encode_key(
            KeyCode::Char('a'),
            Modifiers(Modifiers::CTRL | Modifiers::ALT),
            KeyEventKind::Press
        )
        .unwrap(),
        b"\x1b\x01"
    );

    // Shift+Tab -> backtab ESC [ Z
    assert_eq!(
        vt.encode_key(
            KeyCode::Tab,
            Modifiers(Modifiers::SHIFT),
            KeyEventKind::Press
        )
        .unwrap(),
        b"\x1b[Z"
    );

    // Special keys & function keys
    assert_eq!(
        vt.encode_key(KeyCode::Enter, Modifiers::NONE, KeyEventKind::Press)
            .unwrap(),
        b"\r"
    );
    assert_eq!(
        vt.encode_key(KeyCode::Escape, Modifiers::NONE, KeyEventKind::Press)
            .unwrap(),
        b"\x1b"
    );
    assert_eq!(
        vt.encode_key(KeyCode::Backspace, Modifiers::NONE, KeyEventKind::Press)
            .unwrap(),
        b"\x7f"
    );
    assert_eq!(
        vt.encode_key(KeyCode::Delete, Modifiers::NONE, KeyEventKind::Press)
            .unwrap(),
        b"\x1b[3~"
    );
    assert_eq!(
        vt.encode_key(KeyCode::F(1), Modifiers::NONE, KeyEventKind::Press)
            .unwrap(),
        b"\x1bOP"
    );
    assert_eq!(
        vt.encode_key(KeyCode::F(12), Modifiers::NONE, KeyEventKind::Press)
            .unwrap(),
        b"\x1b[24~"
    );

    // Shifted ASCII & multi-byte UTF-8 chars
    assert_eq!(
        vt.encode_key(KeyCode::Char('A'), Modifiers::NONE, KeyEventKind::Press)
            .unwrap(),
        b"A"
    );
    assert_eq!(
        vt.encode_key(KeyCode::Char('!'), Modifiers::NONE, KeyEventKind::Press)
            .unwrap(),
        b"!"
    );
    assert_eq!(
        vt.encode_key(KeyCode::Char('漢'), Modifiers::NONE, KeyEventKind::Press)
            .unwrap(),
        "漢".as_bytes()
    );

    // Release events are suppressed when Kitty keyboard protocol is inactive
    assert!(vt
        .encode_key(KeyCode::Char('a'), Modifiers::NONE, KeyEventKind::Release)
        .unwrap()
        .is_empty());
    assert!(vt
        .encode_key(KeyCode::Up, Modifiers::NONE, KeyEventKind::Release)
        .unwrap()
        .is_empty());

    // Application cursor keys (DECCKM) -> ESC O A
    vt.feed(b"\x1b[?1h").unwrap();
    let app_up = vt
        .encode_key(KeyCode::Up, Modifiers::NONE, KeyEventKind::Press)
        .unwrap();
    assert_eq!(app_up, b"\x1bOA");

    // Bracketed paste off -> raw bytes unchanged
    assert_eq!(vt.format_paste(b"plain\npaste"), b"plain\npaste");

    // Bracketed paste on -> wraps & sanitizes embedded start/end sequences
    vt.feed(b"\x1b[?2004h").unwrap();
    let pasted = vt.format_paste(b"hello\x1b[201~evil\x1b[200~nested");
    assert_eq!(pasted, b"\x1b[200~helloevilnested\x1b[201~");
}
