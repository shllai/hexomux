use crate::*;

fn sample_rich_row(cols: u16) -> GridRow {
    let mut cells = vec![Cell::blank(); usize::from(cols)];
    let rgb_style = CellStyle {
        fg: Color::Rgb(255, 128, 64),
        bg: Color::Indexed(236),
        underline_color: Color::Rgb(0, 220, 180),
        attrs: CellAttrs(CellAttrs::BOLD | CellAttrs::ITALIC | CellAttrs::UNDERLINE_CURLY),
        hyperlink_id: 42,
    };
    cells[0] = Cell::ascii('H', rgb_style);
    cells[1] = Cell::ascii('i', rgb_style);
    cells[2] = Cell::wide(
        '漢',
        CellStyle {
            fg: Color::Indexed(14),
            ..CellStyle::default()
        },
    );
    cells[3] = Cell::spacer_tail(CellStyle {
        fg: Color::Indexed(14),
        ..CellStyle::default()
    });
    cells[4] = Cell::grapheme("👨‍👩‍👧‍👦", CellWidth::Wide, CellStyle::default());
    cells[5] = Cell::spacer_tail(CellStyle::default());
    cells[6] = Cell::grapheme("e\u{0301}", CellWidth::Normal, CellStyle::default());
    if cols > 1 {
        cells[usize::from(cols) - 1] = Cell::spacer_head(CellStyle::default());
    }
    GridRow {
        flags: RowFlags(RowFlags::WRAPPED),
        cells,
    }
}

#[test]
fn round_trip_all_message_variants() {
    let tref = TerminalRef::new(0xDEAD_BEEF_0001, 7);
    let info = TerminalInfo {
        terminal_ref: tref,
        cols: 80,
        rows: 24,
        state: TerminalState::Running,
        title: "hexomux-test".into(),
        created_at_ms: 1_700_000_000_000,
    };
    let cursor = CursorState {
        col: 12,
        row: 3,
        visible: true,
        shape: CursorShape::Bar,
        blinking: true,
    };
    let modes = TerminalModes(
        TerminalModes::AUTO_WRAP
            | TerminalModes::BRACKETED_PASTE
            | TerminalModes::MOUSE_SGR_EXT
            | TerminalModes::SYNCHRONIZED_OUTPUT,
    );

    let messages = vec![
        Message::Hello {
            client_min_version: 1,
            client_max_version: 1,
            capabilities: Capabilities::ALL_V1,
            max_frame_payload_len: DEFAULT_MAX_FRAME_PAYLOAD_LEN,
            client_name: "test-client".into(),
        },
        Message::Welcome {
            negotiated_version: PROTOCOL_VERSION_V1,
            server_capabilities: Capabilities::ALL_V1,
            negotiated_capabilities: Capabilities::FRAGMENTATION.union(Capabilities::SCROLLBACK),
            max_frame_payload_len: DEFAULT_MAX_FRAME_PAYLOAD_LEN,
            max_paste_len: MAX_PASTE_LEN as u32,
            server_name: "hexomux-mock".into(),
            server_instance_id: 0x1234_5678_9ABC_DEF0,
        },
        Message::Ping {
            nonce: 99,
            timestamp_us: 123_456_789,
        },
        Message::Pong {
            nonce: 99,
            timestamp_us: 123_456_789,
        },
        Message::Ok,
        Message::Error {
            code: ErrorCode::IncarnationMismatch,
            terminal_ref: Some(tref),
            message: "stale incarnation".into(),
        },
        Message::Error {
            code: ErrorCode::UnsupportedVersion,
            terminal_ref: None,
            message: "version 2 not supported".into(),
        },
        Message::Error {
            code: ErrorCode::ReadOnly,
            terminal_ref: Some(tref),
            message: "read-only observer cannot send input or resize".into(),
        },
        Message::TerminalCreate {
            cols: 120,
            rows: 40,
            argv: vec!["/bin/sh".into(), "-c".into(), "echo hi".into()],
            cwd: Some("/tmp".into()),
            env: vec![("TERM".into(), "xterm-256color".into())],
        },
        Message::TerminalCreateResponse { info: info.clone() },
        Message::TerminalList,
        Message::TerminalListResponse {
            terminals: vec![
                info.clone(),
                TerminalInfo {
                    terminal_ref: TerminalRef::new(2, 1),
                    cols: 80,
                    rows: 24,
                    state: TerminalState::Exited {
                        exit_code: Some(0),
                        signal: None,
                    },
                    title: String::new(),
                    created_at_ms: 42,
                },
            ],
        },
        Message::TerminalClose {
            terminal_ref: tref,
            force: true,
        },
        Message::TerminalRespawn {
            terminal_ref: tref,
            argv: vec!["/bin/bash".into()],
            cwd: None,
            env: vec![],
        },
        Message::TerminalRespawnResponse {
            info: TerminalInfo {
                terminal_ref: TerminalRef::new(tref.terminal_id.0, tref.incarnation.0 + 1),
                ..info.clone()
            },
        },
        Message::TerminalSignal {
            terminal_ref: tref,
            signal: SignalKind::SigTerm,
        },
        Message::TerminalSignal {
            terminal_ref: tref,
            signal: SignalKind::Raw(42),
        },
        Message::TerminalWait {
            terminal_ref: tref,
            timeout_ms: 5000,
        },
        Message::TerminalWaitResponse {
            terminal_ref: tref,
            status: WaitStatus::Exited {
                exit_code: None,
                signal: Some(9),
            },
        },
        Message::TerminalStateChanged {
            terminal_ref: tref,
            state: TerminalState::Exited {
                exit_code: Some(130),
                signal: Some(2),
            },
        },
        Message::Subscribe {
            terminal_id: tref.terminal_id,
            incarnation: Some(tref.incarnation),
            priority: SubscriptionPriority::High,
            max_fps: 60,
            flags: SubscribeFlags(
                SubscribeFlags::REQUEST_INITIAL_SNAPSHOT
                    | SubscribeFlags::INCLUDE_EVENTS
                    | SubscribeFlags::READ_ONLY,
            ),
        },
        Message::SubscribeResponse {
            terminal_ref: tref,
            priority: SubscriptionPriority::High,
            effective_max_fps: 60,
        },
        Message::Unsubscribe {
            terminal_id: tref.terminal_id,
        },
        Message::Resync {
            terminal_ref: tref,
            last_seen_seq: 100,
        },
        Message::SetPriority {
            terminal_id: tref.terminal_id,
            priority: SubscriptionPriority::Low,
            max_fps: 10,
        },
        Message::GridSnapshot {
            terminal_ref: tref,
            frame_seq: 1,
            cols: 16,
            rows: 3,
            screen: ScreenKind::Normal,
            cursor,
            modes,
            title: "demo".into(),
            scrollback_lines: 250,
            rows_data: vec![sample_rich_row(16), GridRow::blank(16), sample_rich_row(16)],
        },
        Message::GridUpdate {
            terminal_ref: tref,
            base_seq: 1,
            frame_seq: 4,
            cols: 16,
            rows: 3,
            screen: ScreenKind::Alternate,
            cursor: CursorState {
                shape: CursorShape::HollowBlock,
                ..cursor
            },
            modes,
            title: Some("vim".into()),
            scrollback_lines: 250,
            dirty_rows: vec![DirtyRow {
                row_index: 1,
                row: sample_rich_row(16),
            }],
        },
        Message::InputText {
            terminal_ref: tref,
            text: "hello 世界 🚀".into(),
        },
        Message::InputKey {
            terminal_ref: tref,
            key: KeyCode::F(12),
            modifiers: Modifiers(Modifiers::CTRL | Modifiers::SHIFT),
            event_kind: KeyEventKind::Press,
        },
        Message::InputKey {
            terminal_ref: tref,
            key: KeyCode::Char('c'),
            modifiers: Modifiers(Modifiers::CTRL),
            event_kind: KeyEventKind::Repeat,
        },
        Message::InputPaste {
            terminal_ref: tref,
            data: b"multi\nline\tpaste".to_vec(),
        },
        Message::InputRaw {
            terminal_ref: tref,
            bytes: vec![0x1b, b'[', b'A'],
        },
        Message::Resize {
            terminal_ref: tref,
            cols: 132,
            rows: 43,
            cell_width_px: 9,
            cell_height_px: 18,
        },
        Message::ScrollbackGet {
            terminal_ref: tref,
            anchor: ScrollbackAnchor::OffsetFromBottom(10),
            limit: 50,
        },
        Message::ScrollbackGet {
            terminal_ref: tref,
            anchor: ScrollbackAnchor::BeforeLineId(42),
            limit: 25,
        },
        Message::ScrollbackGet {
            terminal_ref: tref,
            anchor: ScrollbackAnchor::FromLineId(1),
            limit: 100,
        },
        Message::ScrollbackPage {
            terminal_ref: tref,
            total_lines: 500,
            offset_from_bottom: 10,
            history_epoch: 3,
            earliest_line_id: 101,
            first_line_id: 489,
            truncated_lines: 100,
            flags: ScrollbackPageFlags(
                ScrollbackPageFlags::HAS_MORE_OLDER | ScrollbackPageFlags::HISTORY_TRUNCATED,
            ),
            cols: 16,
            rows: vec![sample_rich_row(16), GridRow::blank(16)],
        },
        Message::ScrollbackPage {
            terminal_ref: tref,
            total_lines: 0,
            offset_from_bottom: 0,
            history_epoch: 1,
            earliest_line_id: 1,
            first_line_id: 0,
            truncated_lines: 0,
            flags: ScrollbackPageFlags(ScrollbackPageFlags::ALT_SCREEN_ACTIVE),
            cols: 80,
            rows: vec![],
        },
        Message::TerminalEvent {
            terminal_ref: tref,
            event_seq: 1,
            event: TerminalEvent::Bell,
        },
        Message::TerminalEvent {
            terminal_ref: tref,
            event_seq: 2,
            event: TerminalEvent::ClipboardSet {
                target: ClipboardTarget::Clipboard,
                data: b"copied text".to_vec(),
            },
        },
        Message::TerminalEvent {
            terminal_ref: tref,
            event_seq: 3,
            event: TerminalEvent::Progress {
                state: ProgressState::Normal,
                percent: 75,
            },
        },
        Message::TerminalEvent {
            terminal_ref: tref,
            event_seq: 4,
            event: TerminalEvent::HyperlinkDefine {
                hyperlink_id: 42,
                uri: "https://example.com/docs".into(),
                id_param: Some("doc-42".into()),
            },
        },
        Message::TerminalEvent {
            terminal_ref: tref,
            event_seq: 5,
            event: TerminalEvent::FocusChanged { focused: true },
        },
        Message::TerminalEvent {
            terminal_ref: tref,
            event_seq: 6,
            event: TerminalEvent::MouseModeChanged {
                tracking: MouseTrackingMode::AnyEvent,
                sgr_encoding: true,
            },
        },
        Message::InputMouse {
            terminal_ref: tref,
            kind: MouseEventKind::Press,
            button: MouseButton::Left,
            col: 10,
            row: 5,
            modifiers: Modifiers(Modifiers::ALT),
        },
        Message::InputFocus {
            terminal_ref: tref,
            focused: false,
        },
    ];

    for (idx, msg) in messages.iter().enumerate() {
        let req_id = (idx as u32) + 1;
        let frames = msg
            .to_frames(req_id, DEFAULT_MAX_FRAME_PAYLOAD_LEN, 1)
            .expect("encode should succeed");
        assert_eq!(frames.len(), 1);
        let raw = frames[0].encode_to_vec().expect("frame wire encode");
        let (decoded_frame, consumed) =
            Frame::decode_from_slice(&raw, DEFAULT_MAX_FRAME_PAYLOAD_LEN)
                .expect("frame wire decode");
        assert_eq!(consumed, raw.len());
        let mut reassembler = FragmentReassembler::new();
        let reassembled = reassembler
            .push(decoded_frame)
            .expect("reassemble")
            .expect("single frame completes immediately");
        let (decoded_req_id, decoded_msg) =
            Message::from_reassembled(&reassembled).expect("decode payload");
        assert_eq!(decoded_req_id, req_id);
        assert_eq!(&decoded_msg, msg, "mismatch on message index {idx}");
    }
}

#[test]
fn rejects_bad_magic_and_unknown_versions() {
    // Bad magic
    let mut bytes = Frame::unfragmented(Opcode::Ok.to_u16(), 1, vec![])
        .unwrap()
        .encode_to_vec()
        .unwrap();
    bytes[0] = b'X';
    let err = Frame::decode_from_slice(&bytes, DEFAULT_MAX_FRAME_PAYLOAD_LEN).unwrap_err();
    assert!(matches!(
        err,
        ProtocolError::InvalidMagic([b'X', b'M', b'X', b'P'])
    ));

    // Unknown versions: 0, 2, 99
    for bad_ver in [0u16, 2u16, 99u16] {
        let mut hdr = FrameHeader {
            version: bad_ver,
            opcode: Opcode::Hello.to_u16(),
            flags: FrameFlags::NONE,
            request_id: 1,
            payload_len: 0,
        }
        .encode();
        let err = FrameHeader::decode(&hdr, DEFAULT_MAX_FRAME_PAYLOAD_LEN).unwrap_err();
        assert!(matches!(
            err,
            ProtocolError::UnsupportedVersion {
                found,
                supported_min: 1,
                supported_max: 1
            } if found == bad_ver
        ));
        // Ensure magic wasn't corrupted
        hdr[0] = b'H';
    }
}

#[test]
fn rejects_invalid_header_flags_reserved_and_oversized_frames() {
    let base = FrameHeader {
        version: PROTOCOL_VERSION_V1,
        opcode: Opcode::Ok.to_u16(),
        flags: FrameFlags::NONE,
        request_id: 1,
        payload_len: 0,
    };

    // Non-zero reserved field
    let mut raw = base.encode();
    raw[10] = 0x01;
    assert!(matches!(
        FrameHeader::decode(&raw, DEFAULT_MAX_FRAME_PAYLOAD_LEN),
        Err(ProtocolError::NonZeroReserved(1))
    ));

    // Unknown flag bit
    let mut raw = base.encode();
    raw[8] = 0x80;
    assert!(matches!(
        FrameHeader::decode(&raw, DEFAULT_MAX_FRAME_PAYLOAD_LEN),
        Err(ProtocolError::InvalidFlags(0x0080))
    ));

    // FRAGMENT_FIRST without FRAGMENTED
    let mut raw = base.encode();
    raw[8] = FrameFlags::FRAGMENT_FIRST as u8;
    assert!(matches!(
        FrameHeader::decode(&raw, DEFAULT_MAX_FRAME_PAYLOAD_LEN),
        Err(ProtocolError::InvalidFlags(_))
    ));

    // Oversized payload relative to negotiated limit
    let oversized = FrameHeader {
        payload_len: MIN_FRAME_PAYLOAD_LEN + 1,
        ..base
    }
    .encode();
    assert!(matches!(
        FrameHeader::decode(&oversized, MIN_FRAME_PAYLOAD_LEN),
        Err(ProtocolError::FrameTooLarge { .. })
    ));

    // Trailing garbage bytes rejected by Message::decode_payload
    let mut payload = Message::Ping {
        nonce: 1,
        timestamp_us: 2,
    }
    .encode_payload()
    .unwrap();
    payload.push(0xFF);
    assert!(matches!(
        Message::decode_payload(Opcode::Ping, &payload),
        Err(ProtocolError::TrailingBytes(1))
    ));
}

#[test]
fn enforces_payload_bounds_and_grid_invariants() {
    let tref = TerminalRef::new(1, 1);

    // Oversized paste
    let huge_paste = Message::InputPaste {
        terminal_ref: tref,
        data: vec![b'A'; MAX_PASTE_LEN + 1],
    };
    assert!(matches!(
        huge_paste.encode_payload(),
        Err(ProtocolError::LimitExceeded {
            field: "input.paste",
            ..
        })
    ));

    // Invalid grid dimensions (0 and > MAX_GRID_COLS)
    assert!(validate_grid_dims(0, 24).is_err());
    assert!(validate_grid_dims(80, 0).is_err());
    assert!(validate_grid_dims(MAX_GRID_COLS + 1, 24).is_err());
    assert!(validate_grid_dims(80, MAX_GRID_ROWS + 1).is_err());

    // Invalid GridUpdate sequence ordering (frame_seq <= base_seq)
    let bad_update = Message::GridUpdate {
        terminal_ref: tref,
        base_seq: 5,
        frame_seq: 5,
        cols: 10,
        rows: 2,
        screen: ScreenKind::Normal,
        cursor: CursorState {
            col: 0,
            row: 0,
            visible: true,
            shape: CursorShape::Block,
            blinking: false,
        },
        modes: TerminalModes::NONE,
        title: None,
        scrollback_lines: 0,
        dirty_rows: vec![],
    };
    assert!(bad_update.encode_payload().is_err());

    // Oversized grapheme cluster
    let mut row = GridRow::blank(4);
    row.cells[0] = Cell::grapheme(
        "a".repeat(MAX_GRAPHEME_BYTES + 1),
        CellWidth::Normal,
        CellStyle::default(),
    );
    let snap = Message::GridSnapshot {
        terminal_ref: tref,
        frame_seq: 1,
        cols: 4,
        rows: 1,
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
        rows_data: vec![row],
    };
    assert!(matches!(
        snap.encode_payload(),
        Err(ProtocolError::LimitExceeded {
            field: "cell.grapheme",
            ..
        })
    ));
}

#[test]
fn fragmentation_and_interleaved_reassembly() {
    let payload_a: Vec<u8> = (0..10_000).map(|i| (i % 251) as u8).collect();
    let payload_b: Vec<u8> = (0..3_500).map(|i| ((i * 7) % 251) as u8).collect();

    // Fragment both with a small 1024-byte frame ceiling
    let frames_a =
        fragment_payload(Opcode::GridSnapshot.to_u16(), 0, &payload_a, 1024, 10).unwrap();
    let frames_b = fragment_payload(Opcode::GridUpdate.to_u16(), 0, &payload_b, 1024, 20).unwrap();
    assert!(frames_a.len() >= 10);
    assert!(frames_b.len() >= 4);

    // Interleave stream B and an unfragmented Ping inside stream A
    let mut wire_seq = Vec::new();
    let max_len = frames_a.len().max(frames_b.len());
    for i in 0..max_len {
        if i < frames_a.len() {
            wire_seq.push(frames_a[i].clone());
        }
        if i == 2 {
            let ping = Message::Ping {
                nonce: 777,
                timestamp_us: 888,
            }
            .to_frames(55, 1024, 99)
            .unwrap();
            wire_seq.extend(ping);
        }
        if i < frames_b.len() {
            wire_seq.push(frames_b[i].clone());
        }
    }

    let mut reassembler = FragmentReassembler::new();
    let mut completed = Vec::new();
    for frame in wire_seq {
        assert!(frame.payload.len() <= 1024);
        if let Some(msg) = reassembler.push(frame).unwrap() {
            completed.push(msg);
        }
    }
    assert_eq!(reassembler.inflight_count(), 0);
    assert_eq!(completed.len(), 3);
    // Ping finishes first, then B, then A
    assert_eq!(completed[0].opcode, Opcode::Ping.to_u16());
    assert_eq!(completed[0].request_id, 55);
    assert_eq!(completed[1].opcode, Opcode::GridUpdate.to_u16());
    assert_eq!(completed[1].payload, payload_b);
    assert_eq!(completed[2].opcode, Opcode::GridSnapshot.to_u16());
    assert_eq!(completed[2].payload, payload_a);
}

#[test]
fn reassembler_rejects_out_of_order_and_mismatched_fragments() {
    let payload = vec![0xAB; 2500];
    let frames = fragment_payload(Opcode::GridSnapshot.to_u16(), 0, &payload, 1024, 7).unwrap();
    assert_eq!(frames.len(), 3);

    // Out of order: 0 then 2
    let mut r = FragmentReassembler::new();
    assert!(r.push(frames[0].clone()).unwrap().is_none());
    assert!(matches!(
        r.push(frames[2].clone()),
        Err(ProtocolError::FragmentError(_))
    ));

    // Mismatched opcode on second fragment
    let mut r = FragmentReassembler::new();
    assert!(r.push(frames[0].clone()).unwrap().is_none());
    let mut bad = frames[1].clone();
    bad.header.opcode = Opcode::GridUpdate.to_u16();
    assert!(matches!(r.push(bad), Err(ProtocolError::FragmentError(_))));
}

#[test]
fn capability_gating_requirements_are_explicit() {
    let tref = TerminalRef::new(1, 1);
    assert_eq!(
        Message::ScrollbackGet {
            terminal_ref: tref,
            anchor: ScrollbackAnchor::OffsetFromBottom(0),
            limit: 10
        }
        .required_capability(),
        Capabilities::SCROLLBACK
    );
    assert_eq!(
        Message::ScrollbackPage {
            terminal_ref: tref,
            total_lines: 0,
            offset_from_bottom: 0,
            history_epoch: 1,
            earliest_line_id: 1,
            first_line_id: 0,
            truncated_lines: 0,
            flags: ScrollbackPageFlags::NONE,
            cols: 80,
            rows: vec![],
        }
        .required_capability(),
        Capabilities::SCROLLBACK
    );
    assert_eq!(
        Message::InputMouse {
            terminal_ref: tref,
            kind: MouseEventKind::Press,
            button: MouseButton::Left,
            col: 0,
            row: 0,
            modifiers: Modifiers::NONE
        }
        .required_capability(),
        Capabilities::EVENTS_MOUSE
    );
    assert_eq!(
        Message::InputFocus {
            terminal_ref: tref,
            focused: true
        }
        .required_capability(),
        Capabilities::EVENTS_FOCUS
    );
    assert_eq!(
        Message::TerminalEvent {
            terminal_ref: tref,
            event_seq: 1,
            event: TerminalEvent::Bell
        }
        .required_capability(),
        Capabilities::EVENTS_BELL
    );
    assert_eq!(
        Message::TerminalEvent {
            terminal_ref: tref,
            event_seq: 1,
            event: TerminalEvent::Progress {
                state: ProgressState::Normal,
                percent: 50
            }
        }
        .required_capability(),
        Capabilities::EVENTS_PROGRESS
    );
    assert_eq!(
        Message::TerminalEvent {
            terminal_ref: tref,
            event_seq: 1,
            event: TerminalEvent::ClipboardSet {
                target: ClipboardTarget::Clipboard,
                data: b"abc".to_vec(),
            }
        }
        .required_capability(),
        Capabilities::EVENTS_CLIPBOARD
    );
    assert_eq!(
        Message::TerminalEvent {
            terminal_ref: tref,
            event_seq: 1,
            event: TerminalEvent::HyperlinkDefine {
                hyperlink_id: 1,
                uri: "https://example.com".into(),
                id_param: None,
            }
        }
        .required_capability(),
        Capabilities::EVENTS_HYPERLINKS
    );
    assert_eq!(
        Message::TerminalEvent {
            terminal_ref: tref,
            event_seq: 1,
            event: TerminalEvent::FocusChanged { focused: true }
        }
        .required_capability(),
        Capabilities::EVENTS_FOCUS
    );
    assert_eq!(
        Message::TerminalEvent {
            terminal_ref: tref,
            event_seq: 1,
            event: TerminalEvent::MouseModeChanged {
                tracking: MouseTrackingMode::ButtonEvent,
                sgr_encoding: true,
            }
        }
        .required_capability(),
        Capabilities::EVENTS_MOUSE
    );
}

#[test]
fn rejects_malformed_scrollback_and_event_payloads() {
    let tref = TerminalRef::new(9, 2);

    // Invalid ScrollbackGet: zero line_id anchors and out-of-range limits
    for bad_req in [
        Message::ScrollbackGet {
            terminal_ref: tref,
            anchor: ScrollbackAnchor::BeforeLineId(0),
            limit: 10,
        },
        Message::ScrollbackGet {
            terminal_ref: tref,
            anchor: ScrollbackAnchor::FromLineId(0),
            limit: 10,
        },
        Message::ScrollbackGet {
            terminal_ref: tref,
            anchor: ScrollbackAnchor::OffsetFromBottom(0),
            limit: 0,
        },
        Message::ScrollbackGet {
            terminal_ref: tref,
            anchor: ScrollbackAnchor::OffsetFromBottom(0),
            limit: MAX_SCROLLBACK_PAGE_ROWS + 1,
        },
    ] {
        assert!(
            bad_req.encode_payload().is_err(),
            "should reject {bad_req:?}"
        );
    }

    // Invalid ScrollbackAnchor wire tag (99)
    let mut raw_get = Message::ScrollbackGet {
        terminal_ref: tref,
        anchor: ScrollbackAnchor::OffsetFromBottom(0),
        limit: 10,
    }
    .encode_payload()
    .unwrap();
    raw_get[16] = 99;
    assert!(Message::decode_payload(Opcode::ScrollbackGet, &raw_get).is_err());

    // Invalid ScrollbackPage invariants
    for bad_page in [
        Message::ScrollbackPage {
            terminal_ref: tref,
            total_lines: 0,
            offset_from_bottom: 0,
            history_epoch: 0, // invalid
            earliest_line_id: 1,
            first_line_id: 0,
            truncated_lines: 0,
            flags: ScrollbackPageFlags::NONE,
            cols: 80,
            rows: vec![],
        },
        Message::ScrollbackPage {
            terminal_ref: tref,
            total_lines: 0,
            offset_from_bottom: 0,
            history_epoch: 1,
            earliest_line_id: 0, // invalid
            first_line_id: 0,
            truncated_lines: 0,
            flags: ScrollbackPageFlags::NONE,
            cols: 80,
            rows: vec![],
        },
        Message::ScrollbackPage {
            terminal_ref: tref,
            total_lines: 0,
            offset_from_bottom: 0,
            history_epoch: 1,
            earliest_line_id: 1,
            first_line_id: 5, // invalid when rows empty
            truncated_lines: 0,
            flags: ScrollbackPageFlags::NONE,
            cols: 80,
            rows: vec![],
        },
        Message::ScrollbackPage {
            terminal_ref: tref,
            total_lines: 1,
            offset_from_bottom: 0,
            history_epoch: 1,
            earliest_line_id: 1,
            first_line_id: 0, // invalid when rows non-empty
            truncated_lines: 0,
            flags: ScrollbackPageFlags::NONE,
            cols: 80,
            rows: vec![GridRow::blank(80)],
        },
        Message::ScrollbackPage {
            terminal_ref: tref,
            total_lines: 0,
            offset_from_bottom: 0,
            history_epoch: 1,
            earliest_line_id: 1,
            first_line_id: 0,
            truncated_lines: 0,
            flags: ScrollbackPageFlags(0x8000), // reserved bit
            cols: 80,
            rows: vec![],
        },
    ] {
        assert!(
            bad_page.encode_payload().is_err(),
            "should reject {bad_page:?}"
        );
    }

    // Invalid TerminalEvent payloads
    for bad_ev in [
        Message::TerminalEvent {
            terminal_ref: tref,
            event_seq: 0,
            event: TerminalEvent::Bell,
        },
        Message::TerminalEvent {
            terminal_ref: tref,
            event_seq: 1,
            event: TerminalEvent::Progress {
                state: ProgressState::Normal,
                percent: 101,
            },
        },
        Message::TerminalEvent {
            terminal_ref: tref,
            event_seq: 1,
            event: TerminalEvent::HyperlinkDefine {
                hyperlink_id: 0,
                uri: "https://example.com".into(),
                id_param: None,
            },
        },
        Message::TerminalEvent {
            terminal_ref: tref,
            event_seq: 1,
            event: TerminalEvent::ClipboardSet {
                target: ClipboardTarget::Clipboard,
                data: vec![b'x'; MAX_PASTE_LEN + 1],
            },
        },
    ] {
        assert!(bad_ev.encode_payload().is_err(), "should reject {bad_ev:?}");
    }

    // Corrupted wire bytes for TerminalEvent (unknown variant tag & truncated payload)
    let mut raw_ev = Message::TerminalEvent {
        terminal_ref: tref,
        event_seq: 1,
        event: TerminalEvent::Bell,
    }
    .encode_payload()
    .unwrap();
    raw_ev[24] = 99;
    assert!(Message::decode_payload(Opcode::TerminalEvent, &raw_ev).is_err());
    assert!(Message::decode_payload(Opcode::TerminalEvent, &raw_ev[..10]).is_err());

    // Invalid InputMouse modifiers (reserved bit 7)
    assert!(Message::InputMouse {
        terminal_ref: tref,
        kind: MouseEventKind::Press,
        button: MouseButton::Left,
        col: 0,
        row: 0,
        modifiers: Modifiers(0x80),
    }
    .encode_payload()
    .is_err());
}

#[test]
fn round_trip_restorable_metadata_ownership_and_lifecycle_messages() {
    use std::collections::BTreeMap;

    let tref = TerminalRef::new(777, 3);
    let mut labels = BTreeMap::new();
    labels.insert("role".into(), "agent".into());
    labels.insert("plan".into(), "shl-103".into());

    let restorable_info = TerminalInfo {
        terminal_ref: tref,
        cols: 120,
        rows: 36,
        state: TerminalState::Restorable,
        title: "restored-shell".into(),
        created_at_ms: 1_700_000_999_000,
    };

    let msgs = vec![
        Message::TerminalListResponse {
            terminals: vec![restorable_info.clone()],
        },
        Message::TerminalStateChanged {
            terminal_ref: tref,
            state: TerminalState::Restorable,
        },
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
        Message::TerminalEvent {
            terminal_ref: tref,
            event_seq: 9,
            event: TerminalEvent::OwnershipChanged {
                owner_connected: true,
                is_owner: true,
            },
        },
        Message::TerminalEvent {
            terminal_ref: tref,
            event_seq: 10,
            event: TerminalEvent::OwnershipChanged {
                owner_connected: false,
                is_owner: false,
            },
        },
        Message::TerminalDescribe {
            terminal_id: tref.terminal_id,
            incarnation: None,
        },
        Message::TerminalDescribe {
            terminal_id: tref.terminal_id,
            incarnation: Some(tref.incarnation),
        },
        Message::TerminalDescribeResponse {
            details: TerminalDetails {
                info: restorable_info.clone(),
                cwd: "/home/ubuntu/code/shllai/hexomux".into(),
                shell_pid: Some(4242),
                foreground_pid: Some(4299),
                foreground_comm: Some("nvim".into()),
                argv: vec!["/bin/zsh".into(), "-l".into()],
                labels: labels.clone(),
                owner_connected: true,
                subscriber_count: 3,
            },
        },
        Message::TerminalSetLabels {
            terminal_id: tref.terminal_id,
            incarnation: Some(tref.incarnation),
            replace: false,
            set: labels,
            remove: vec!["obsolete".into()],
        },
        Message::SubscribeLifecycle,
        Message::UnsubscribeLifecycle,
        Message::LifecycleEvent {
            seq: 1,
            event: LifecycleEvent::Created {
                info: restorable_info.clone(),
            },
        },
        Message::LifecycleEvent {
            seq: 2,
            event: LifecycleEvent::Respawned {
                info: TerminalInfo {
                    state: TerminalState::Running,
                    ..restorable_info
                },
            },
        },
        Message::LifecycleEvent {
            seq: 3,
            event: LifecycleEvent::Exited {
                terminal_ref: tref,
                exit_code: Some(0),
                signal: None,
            },
        },
        Message::LifecycleEvent {
            seq: 4,
            event: LifecycleEvent::Closed { terminal_ref: tref },
        },
        Message::LifecycleEvent {
            seq: 5,
            event: LifecycleEvent::TitleChanged {
                terminal_ref: tref,
                title: "vim main.rs".into(),
            },
        },
        Message::LifecycleEvent {
            seq: 6,
            event: LifecycleEvent::CwdChanged {
                terminal_ref: tref,
                cwd: "/tmp/work".into(),
            },
        },
    ];

    for msg in msgs {
        let payload = msg.encode_payload().expect("encode shl-103 message");
        let decoded =
            Message::decode_payload(msg.opcode(), &payload).expect("decode shl-103 message");
        assert_eq!(msg, decoded);
    }

    // Downgrade helper for legacy clients without CAP_RESTORABLE_STATE
    assert_eq!(
        TerminalState::Restorable.downgrade_for_caps(Capabilities::V1_BASE),
        TerminalState::Exited {
            exit_code: None,
            signal: None,
        }
    );
    assert_eq!(
        TerminalState::Restorable.downgrade_for_caps(Capabilities::RESTORABLE_STATE),
        TerminalState::Restorable
    );

    // Capability gating checks for new opcodes & flags
    assert_eq!(
        Message::Subscribe {
            terminal_id: tref.terminal_id,
            incarnation: None,
            priority: SubscriptionPriority::High,
            max_fps: 60,
            flags: SubscribeFlags(SubscribeFlags::TAKE_OWNERSHIP),
        }
        .required_capability(),
        Capabilities::OWNERSHIP_TAKEOVER
    );
    assert_eq!(
        Message::TerminalEvent {
            terminal_ref: tref,
            event_seq: 1,
            event: TerminalEvent::OwnershipChanged {
                owner_connected: true,
                is_owner: false,
            },
        }
        .required_capability(),
        Capabilities::OWNERSHIP_TAKEOVER
    );
    assert_eq!(
        Message::TerminalDescribe {
            terminal_id: tref.terminal_id,
            incarnation: None,
        }
        .required_capability(),
        Capabilities::TERMINAL_METADATA
    );
    assert_eq!(
        Message::TerminalSetLabels {
            terminal_id: tref.terminal_id,
            incarnation: None,
            replace: false,
            set: BTreeMap::new(),
            remove: vec![],
        }
        .required_capability(),
        Capabilities::TERMINAL_METADATA
    );
    assert_eq!(
        Message::SubscribeLifecycle.required_capability(),
        Capabilities::LIFECYCLE_EVENTS
    );
    assert_eq!(
        Message::UnsubscribeLifecycle.required_capability(),
        Capabilities::LIFECYCLE_EVENTS
    );
    assert_eq!(
        Message::LifecycleEvent {
            seq: 1,
            event: LifecycleEvent::Closed { terminal_ref: tref },
        }
        .required_capability(),
        Capabilities::LIFECYCLE_EVENTS
    );

    // Negative validation checks: OwnershipChanged(false, true), LifecycleEvent(seq=0), empty label key
    assert!(Message::TerminalEvent {
        terminal_ref: tref,
        event_seq: 1,
        event: TerminalEvent::OwnershipChanged {
            owner_connected: false,
            is_owner: true,
        },
    }
    .encode_payload()
    .is_err());

    assert!(Message::LifecycleEvent {
        seq: 0,
        event: LifecycleEvent::Closed { terminal_ref: tref },
    }
    .encode_payload()
    .is_err());

    let mut bad_labels = BTreeMap::new();
    bad_labels.insert(String::new(), "val".into());
    assert!(Message::TerminalSetLabels {
        terminal_id: tref.terminal_id,
        incarnation: None,
        replace: false,
        set: bad_labels,
        remove: vec![],
    }
    .encode_payload()
    .is_err());
}
