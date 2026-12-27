use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use hexomux_proto::{
    connect_unix_stream, read_frame, write_frame, Capabilities, CellContent, CellStyle, CellWidth,
    ClipboardTarget, Color, CursorShape, CursorState, ErrorCode, Frame, FrameFlags, FrameHeader,
    FramedConn, GridRow, Incarnation, KeyCode, KeyEventKind, Message, Modifiers, MouseButton,
    MouseEventKind, MouseTrackingMode, Opcode, ProgressState, ScreenKind, ScrollbackAnchor,
    ScrollbackPageFlags, SignalKind, SubscribeFlags, SubscriptionPriority, TerminalEvent,
    TerminalModes, TerminalRef, TerminalState, WaitStatus, DEFAULT_MAX_FRAME_PAYLOAD_LEN,
    MIN_FRAME_PAYLOAD_LEN, PROTOCOL_VERSION_V1,
};

use crate::client::{run_smoke_client, SmokeClientConfig};
use crate::fixtures::{build_all_fixtures, verify_fixture_bytes};
use crate::server::{MockServer, MockServerConfig};

static TEST_SOCK_COUNTER: AtomicU64 = AtomicU64::new(1);

fn temp_socket_path(label: &str) -> PathBuf {
    let id = TEST_SOCK_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    std::env::temp_dir().join(format!("hexomux-test-{pid}-{id}-{label}.sock"))
}

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("fixtures")
        .join("v1")
}

#[test]
fn golden_fixtures_match_disk_and_pass_all_invariants() {
    let dir = fixtures_dir();
    let specs = build_all_fixtures().expect("generate fixtures");
    assert_eq!(specs.len(), 8);

    for spec in &specs {
        let on_disk = std::fs::read(dir.join(spec.name))
            .unwrap_or_else(|e| panic!("missing checked-in fixture {}: {e}", spec.name));
        assert_eq!(
            on_disk, spec.bytes,
            "checked-in fixture {} diverged from deterministic generator",
            spec.name
        );

        let (summary, msgs) = verify_fixture_bytes(&on_disk)
            .unwrap_or_else(|e| panic!("fixture {} failed verification: {e}", spec.name));
        assert_eq!(summary.wire_frame_count, spec.wire_frame_count);
        assert_eq!(summary.logical_message_count, spec.logical_message_count);

        match spec.name {
            "normal_screen_basic.hmx" => {
                assert_eq!(summary.snapshots, 1);
                assert_eq!(summary.updates, 1);
            }
            "alternate_screen_switch.hmx" => {
                let screens: Vec<ScreenKind> = msgs
                    .iter()
                    .filter_map(|(_, m)| match m {
                        Message::GridSnapshot { screen, .. }
                        | Message::GridUpdate { screen, .. } => Some(*screen),
                        _ => None,
                    })
                    .collect();
                assert_eq!(
                    screens,
                    vec![
                        ScreenKind::Normal,
                        ScreenKind::Alternate,
                        ScreenKind::Alternate,
                        ScreenKind::Normal,
                    ]
                );
            }
            "truecolor_gradient.hmx" => {
                let mut saw_rgb = false;
                let mut saw_ul_rgb = false;
                for (_, m) in &msgs {
                    if let Message::GridSnapshot { rows_data, .. } = m {
                        for row in rows_data {
                            for cell in &row.cells {
                                if matches!(cell.style.fg, Color::Rgb(_, _, _)) {
                                    saw_rgb = true;
                                }
                                if matches!(cell.style.underline_color, Color::Rgb(_, _, _)) {
                                    saw_ul_rgb = true;
                                }
                            }
                        }
                    }
                }
                assert!(saw_rgb && saw_ul_rgb);
            }
            "wide_cjk_and_wraps.hmx" => {
                let mut saw_wide = false;
                let mut saw_spacer_head = false;
                let mut saw_wrapped = false;
                for (_, m) in &msgs {
                    if let Message::GridSnapshot { rows_data, .. } = m {
                        for row in rows_data {
                            if row.flags.is_wrapped() {
                                saw_wrapped = true;
                            }
                            for cell in &row.cells {
                                if cell.width == CellWidth::Wide {
                                    saw_wide = true;
                                }
                                if cell.width == CellWidth::SpacerHead {
                                    saw_spacer_head = true;
                                }
                            }
                        }
                    }
                }
                assert!(saw_wide && saw_spacer_head && saw_wrapped);
            }
            "emoji_graphemes.hmx" => {
                let mut graphemes = Vec::new();
                for (_, m) in &msgs {
                    if let Message::GridSnapshot { rows_data, .. } = m {
                        for row in rows_data {
                            for cell in &row.cells {
                                if let CellContent::Grapheme(ref g) = cell.content {
                                    graphemes.push(g.as_str());
                                }
                            }
                        }
                    }
                }
                assert!(graphemes.contains(&"👨‍👩‍👧‍👦"));
                assert!(graphemes.contains(&"🇯🇵"));
                assert!(graphemes.contains(&"👍🏽"));
                assert!(graphemes.contains(&"e\u{0301}"));
            }
            "cursor_shapes_and_modes.hmx" => {
                let shapes: Vec<CursorShape> = msgs
                    .iter()
                    .filter_map(|(_, m)| match m {
                        Message::GridSnapshot { cursor, .. }
                        | Message::GridUpdate { cursor, .. } => Some(cursor.shape),
                        _ => None,
                    })
                    .collect();
                assert!(shapes.contains(&CursorShape::Block));
                assert!(shapes.contains(&CursorShape::Underline));
                assert!(shapes.contains(&CursorShape::Bar));
                assert!(shapes.contains(&CursorShape::HollowBlock));
            }
            "interleaved_streams_and_fragmentation.hmx" => {
                assert!(summary.fragmented_frames >= 3);
                assert_eq!(summary.terminal_refs_seen, 2);
                assert_eq!(summary.events, 6);
            }
            "metadata_ownership_and_lifecycle.hmx" => {
                assert_eq!(summary.snapshots, 1);
                assert_eq!(summary.events, 2);
                let has_restorable = msgs.iter().any(|(_, m)| {
                    matches!(
                        m,
                        Message::TerminalListResponse { terminals }
                            if terminals.iter().any(|t| t.state == TerminalState::Restorable)
                    )
                });
                let has_describe = msgs
                    .iter()
                    .any(|(_, m)| matches!(m, Message::TerminalDescribeResponse { .. }));
                let lifecycle_count = msgs
                    .iter()
                    .filter(|(_, m)| matches!(m, Message::LifecycleEvent { .. }))
                    .count();
                assert!(has_restorable);
                assert!(has_describe);
                assert_eq!(lifecycle_count, 6);
            }
            other => panic!("unexpected fixture {other}"),
        }
    }
}

#[test]
fn uds_socket_enforces_same_user_permissions() {
    let sock = temp_socket_path("perms");
    let server = MockServer::start(MockServerConfig {
        initial_terminals: 1,
        ..MockServerConfig::new(&sock)
    })
    .unwrap();

    let meta = std::fs::metadata(server.socket_path()).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    server.shutdown();
}

#[test]
fn server_rejects_unknown_protocol_version_over_uds() {
    let sock = temp_socket_path("bad-ver");
    let server = MockServer::start(MockServerConfig {
        initial_terminals: 1,
        ..MockServerConfig::new(&sock)
    })
    .unwrap();

    // Case 1: Frame header has version = 2
    {
        let mut stream = connect_unix_stream(&sock).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let bad_frame = Frame {
            header: FrameHeader {
                version: 2,
                opcode: Opcode::Hello.to_u16(),
                flags: FrameFlags::NONE,
                request_id: 1,
                payload_len: 0,
            },
            payload: vec![],
        };
        write_frame(&mut stream, &bad_frame, DEFAULT_MAX_FRAME_PAYLOAD_LEN).unwrap();
        let resp = read_frame(&mut stream, DEFAULT_MAX_FRAME_PAYLOAD_LEN).unwrap();
        let msg =
            Message::decode_payload(Opcode::from_u16(resp.header.opcode).unwrap(), &resp.payload)
                .unwrap();
        assert!(matches!(
            msg,
            Message::Error {
                code: ErrorCode::UnsupportedVersion,
                ..
            }
        ));
    }

    // Case 2: Valid v1 frame header, but HELLO advertises only version 2..=3
    {
        let stream = connect_unix_stream(&sock).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut conn = FramedConn::new(stream);
        conn.send_message(
            7,
            &Message::Hello {
                client_min_version: 2,
                client_max_version: 3,
                capabilities: Capabilities::NONE,
                max_frame_payload_len: DEFAULT_MAX_FRAME_PAYLOAD_LEN,
                client_name: "future-client".into(),
            },
        )
        .unwrap();
        let (req_id, msg) = conn.recv_message().unwrap();
        assert_eq!(req_id, 7);
        assert!(matches!(
            msg,
            Message::Error {
                code: ErrorCode::UnsupportedVersion,
                ..
            }
        ));
    }

    server.shutdown();
}

#[test]
fn lifecycle_incarnation_and_capability_gating_over_uds() {
    let sock = temp_socket_path("lifecycle");
    let server = MockServer::start(MockServerConfig {
        initial_terminals: 1,
        fps: 20,
        ..MockServerConfig::new(&sock)
    })
    .unwrap();

    // Client with NO capabilities cannot invoke SCROLLBACK_GET
    {
        let stream = connect_unix_stream(&sock).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut conn = FramedConn::new(stream);
        conn.send_message(
            1,
            &Message::Hello {
                client_min_version: PROTOCOL_VERSION_V1,
                client_max_version: PROTOCOL_VERSION_V1,
                capabilities: Capabilities::NONE,
                max_frame_payload_len: DEFAULT_MAX_FRAME_PAYLOAD_LEN,
                client_name: "minimal-client".into(),
            },
        )
        .unwrap();
        let (_, welcome) = conn.recv_message().unwrap();
        assert!(matches!(welcome, Message::Welcome { .. }));

        conn.send_message(2, &Message::TerminalList).unwrap();
        let (_, list) = conn.recv_message().unwrap();
        let first_ref = match list {
            Message::TerminalListResponse { terminals } => terminals[0].terminal_ref,
            other => panic!("unexpected {other:?}"),
        };

        conn.send_message(
            3,
            &Message::ScrollbackGet {
                terminal_ref: first_ref,
                anchor: hexomux_proto::ScrollbackAnchor::OffsetFromBottom(0),
                limit: 8,
            },
        )
        .unwrap();
        let (id, err) = conn.recv_message().unwrap();
        assert_eq!(id, 3);
        assert!(matches!(
            err,
            Message::Error {
                code: ErrorCode::CapabilityNotNegotiated,
                ..
            }
        ));
    }

    // Full lifecycle client: create -> signal -> wait -> respawn (incarnation++) -> stale ref rejected -> close
    {
        let stream = connect_unix_stream(&sock).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut conn = FramedConn::new(stream);
        conn.send_message(
            1,
            &Message::Hello {
                client_min_version: PROTOCOL_VERSION_V1,
                client_max_version: PROTOCOL_VERSION_V1,
                capabilities: Capabilities::ALL_V1,
                max_frame_payload_len: DEFAULT_MAX_FRAME_PAYLOAD_LEN,
                client_name: "lifecycle-client".into(),
            },
        )
        .unwrap();
        let _ = conn.recv_message().unwrap();

        // Create
        conn.send_message(
            2,
            &Message::TerminalCreate {
                cols: 90,
                rows: 30,
                argv: vec!["/bin/sh".into()],
                cwd: None,
                env: vec![],
            },
        )
        .unwrap();
        let (_, created) = conn.recv_message().unwrap();
        let tref1 = match created {
            Message::TerminalCreateResponse { info } => {
                assert_eq!(info.cols, 90);
                assert_eq!(info.rows, 30);
                assert_eq!(info.terminal_ref.incarnation, Incarnation(1));
                info.terminal_ref
            }
            other => panic!("expected TerminalCreateResponse, got {other:?}"),
        };

        // Signal SIGTERM -> Exited
        conn.send_message(
            3,
            &Message::TerminalSignal {
                terminal_ref: tref1,
                signal: SignalKind::SigTerm,
            },
        )
        .unwrap();
        let (_, ack) = conn.recv_message().unwrap();
        assert_eq!(ack, Message::Ok);
        let (_, state_evt) = conn.recv_message().unwrap();
        assert!(matches!(
            state_evt,
            Message::TerminalStateChanged {
                state: TerminalState::Exited {
                    signal: Some(15),
                    ..
                },
                ..
            }
        ));

        // Wait reports exited
        conn.send_message(
            4,
            &Message::TerminalWait {
                terminal_ref: tref1,
                timeout_ms: 0,
            },
        )
        .unwrap();
        let (_, wait_resp) = conn.recv_message().unwrap();
        assert!(matches!(
            wait_resp,
            Message::TerminalWaitResponse {
                status: WaitStatus::Exited {
                    signal: Some(15),
                    ..
                },
                ..
            }
        ));

        // Respawn increments incarnation
        conn.send_message(
            5,
            &Message::TerminalRespawn {
                terminal_ref: tref1,
                argv: vec![],
                cwd: None,
                env: vec![],
            },
        )
        .unwrap();
        let (_, respawn_resp) = conn.recv_message().unwrap();
        let tref2 = match respawn_resp {
            Message::TerminalRespawnResponse { info } => {
                assert_eq!(info.terminal_ref.terminal_id, tref1.terminal_id);
                assert_eq!(info.terminal_ref.incarnation, Incarnation(2));
                assert_eq!(info.state, TerminalState::Running);
                info.terminal_ref
            }
            other => panic!("expected TerminalRespawnResponse, got {other:?}"),
        };

        // Old incarnation rejected with IncarnationMismatch
        conn.send_message(
            6,
            &Message::InputText {
                terminal_ref: tref1,
                text: "stale".into(),
            },
        )
        .unwrap();
        let (_, err) = conn.recv_message().unwrap();
        assert!(matches!(
            err,
            Message::Error {
                code: ErrorCode::IncarnationMismatch,
                ..
            }
        ));

        // Interactive input + resize + scrollback on new incarnation succeed
        conn.send_message(
            7,
            &Message::InputPaste {
                terminal_ref: tref2,
                data: b"pasted!".to_vec(),
            },
        )
        .unwrap();
        assert_eq!(conn.recv_message().unwrap().1, Message::Ok);

        conn.send_message(
            8,
            &Message::Resize {
                terminal_ref: tref2,
                cols: 100,
                rows: 32,
                cell_width_px: 8,
                cell_height_px: 16,
            },
        )
        .unwrap();
        assert_eq!(conn.recv_message().unwrap().1, Message::Ok);

        conn.send_message(
            9,
            &Message::ScrollbackGet {
                terminal_ref: tref2,
                anchor: hexomux_proto::ScrollbackAnchor::OffsetFromBottom(0),
                limit: 10,
            },
        )
        .unwrap();
        let (_, page) = conn.recv_message().unwrap();
        assert!(matches!(page, Message::ScrollbackPage { cols: 100, .. }));

        // Close
        conn.send_message(
            10,
            &Message::TerminalClose {
                terminal_ref: tref2,
                force: false,
            },
        )
        .unwrap();
        assert_eq!(conn.recv_message().unwrap().1, Message::Ok);
    }

    server.shutdown();
}

#[test]
fn fragmented_large_snapshot_over_uds() {
    let sock = temp_socket_path("fragmented");
    // Large 240x80 terminal exceeds MIN_FRAME_PAYLOAD_LEN (16 KiB) with rich cells,
    // exercising multi-frame fragmentation & reassembly over real Unix domain socket.
    let server = MockServer::start(MockServerConfig {
        initial_terminals: 1,
        fps: 10,
        cols: 240,
        rows: 80,
        max_frame_payload_len: MIN_FRAME_PAYLOAD_LEN,
        ..MockServerConfig::new(&sock)
    })
    .unwrap();

    let mut cfg = SmokeClientConfig::new(&sock);
    cfg.max_frame_payload_len = MIN_FRAME_PAYLOAD_LEN;
    cfg.target_grid_frames = 3;
    cfg.timeout = Duration::from_secs(5);

    let report = run_smoke_client(&cfg).expect("fragmented UDS smoke client should succeed");
    assert_eq!(report.negotiated_max_frame_payload, MIN_FRAME_PAYLOAD_LEN);
    assert!(report.snapshots_received >= 1);
    assert!(report.snapshots_received + report.updates_received >= 3);

    server.shutdown();
}

#[test]
fn priority_pause_resync_and_unsubscribe_over_uds() {
    let sock = temp_socket_path("sub-ctrl");
    let server = MockServer::start(MockServerConfig {
        initial_terminals: 2,
        fps: 30,
        ..MockServerConfig::new(&sock)
    })
    .unwrap();

    let stream = connect_unix_stream(&sock).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut conn = FramedConn::new(stream);
    conn.send_message(
        1,
        &Message::Hello {
            client_min_version: PROTOCOL_VERSION_V1,
            client_max_version: PROTOCOL_VERSION_V1,
            capabilities: Capabilities::ALL_V1,
            max_frame_payload_len: DEFAULT_MAX_FRAME_PAYLOAD_LEN,
            client_name: "sub-ctrl".into(),
        },
    )
    .unwrap();
    let _ = conn.recv_message().unwrap();

    conn.send_message(2, &Message::TerminalList).unwrap();
    let tref = match conn.recv_message().unwrap().1 {
        Message::TerminalListResponse { terminals } => terminals[0].terminal_ref,
        other => panic!("unexpected {other:?}"),
    };

    conn.send_message(
        3,
        &Message::Subscribe {
            terminal_id: tref.terminal_id,
            incarnation: Some(tref.incarnation),
            priority: SubscriptionPriority::High,
            max_fps: 30,
            flags: SubscribeFlags(SubscribeFlags::REQUEST_INITIAL_SNAPSHOT),
        },
    )
    .unwrap();

    // Receive SubscribeResponse + initial GridSnapshot
    let mut got_sub = false;
    let mut got_snap = false;
    while !(got_sub && got_snap) {
        match conn.recv_message().unwrap().1 {
            Message::SubscribeResponse { .. } => got_sub = true,
            Message::GridSnapshot { .. } => got_snap = true,
            _ => {}
        }
    }

    // Pause, then send InputKey, then Resync -> expect explicit GridSnapshot
    conn.send_message(
        4,
        &Message::SetPriority {
            terminal_id: tref.terminal_id,
            priority: SubscriptionPriority::Paused,
            max_fps: 0,
        },
    )
    .unwrap();
    conn.send_message(
        5,
        &Message::InputKey {
            terminal_ref: tref,
            key: KeyCode::Char('x'),
            modifiers: Modifiers(Modifiers::CTRL),
            event_kind: KeyEventKind::Press,
        },
    )
    .unwrap();
    conn.send_message(
        6,
        &Message::Resync {
            terminal_ref: tref,
            last_seen_seq: 1,
        },
    )
    .unwrap();

    let mut resync_snap = false;
    for _ in 0..20 {
        if let Message::GridSnapshot { frame_seq, .. } = conn.recv_message().unwrap().1 {
            if frame_seq > 1 {
                resync_snap = true;
                break;
            }
        }
    }
    assert!(resync_snap, "Resync should deliver fresh GridSnapshot");

    conn.send_message(
        7,
        &Message::Unsubscribe {
            terminal_id: tref.terminal_id,
        },
    )
    .unwrap();

    server.shutdown();
}

#[test]
fn mock_server_streams_1_16_64_100_and_256_synthetic_terminals() {
    for &count in &[1usize, 16, 64, 100, 256] {
        let sock = temp_socket_path(&format!("scale-{count}"));
        let server = MockServer::start(MockServerConfig {
            initial_terminals: count,
            fps: 30,
            cols: 80,
            rows: 24,
            seed: count as u64,
            ..MockServerConfig::new(&sock)
        })
        .unwrap();

        let mut cfg = SmokeClientConfig::new(&sock);
        // Every terminal sends an initial snapshot + at least some dirty-row updates
        cfg.target_grid_frames = count + (count.min(32));
        cfg.timeout = Duration::from_secs(10);

        let report = run_smoke_client(&cfg)
            .unwrap_or_else(|e| panic!("scale={count} smoke test failed: {e}"));

        assert_eq!(report.negotiated_version, PROTOCOL_VERSION_V1);
        assert_eq!(report.terminals_listed, count);
        assert_eq!(report.terminals_subscribed, count);
        assert_eq!(report.unique_terminals_snapped, count);
        assert!(report.snapshots_received >= count);
        assert!(report.updates_received >= 1);
        assert!(report.scrollback_rows_read > 0);

        server.shutdown();
    }
}

#[test]
fn positive_negative_and_unsupported_capability_fixture_stream_parity() {
    use crate::synthetic::{write_grapheme_to_row, write_text_to_row};

    let tref = TerminalRef::new(0x5050, 2);

    // 1. Positive binary wire stream: ScrollbackGet/ScrollbackPage (anchored, wrapped, CJK,
    //    grapheme, truncated, alt-screen) + Resync with zero replayed events + all 6 ordered events
    let mut sb_row0 = GridRow::blank(15);
    write_text_to_row(&mut sb_row0, 0, "日本語漢字한글中", CellStyle::default());
    let mut sb_row1 = GridRow::blank(15);
    write_grapheme_to_row(&mut sb_row1, 0, "👨‍👩‍👧‍👦", true, CellStyle::default());

    let positive_msgs = vec![
        (
            1u32,
            Message::Hello {
                client_min_version: PROTOCOL_VERSION_V1,
                client_max_version: PROTOCOL_VERSION_V1,
                capabilities: Capabilities::ALL_V1,
                max_frame_payload_len: DEFAULT_MAX_FRAME_PAYLOAD_LEN,
                client_name: "shl83-fixture".into(),
            },
        ),
        (
            1,
            Message::Welcome {
                negotiated_version: PROTOCOL_VERSION_V1,
                server_capabilities: Capabilities::ALL_V1,
                negotiated_capabilities: Capabilities::ALL_V1,
                max_frame_payload_len: DEFAULT_MAX_FRAME_PAYLOAD_LEN,
                max_paste_len: hexomux_proto::MAX_PASTE_LEN as u32,
                server_name: "hexomuxd".into(),
                server_instance_id: 42,
            },
        ),
        (
            0,
            Message::GridSnapshot {
                terminal_ref: tref,
                frame_seq: 1,
                cols: 15,
                rows: 2,
                screen: ScreenKind::Normal,
                cursor: CursorState {
                    col: 0,
                    row: 0,
                    visible: true,
                    shape: CursorShape::Block,
                    blinking: false,
                },
                modes: TerminalModes(TerminalModes::AUTO_WRAP),
                title: "sb-ev".into(),
                scrollback_lines: 20,
                rows_data: vec![GridRow::blank(15); 2],
            },
        ),
        (
            2,
            Message::ScrollbackGet {
                terminal_ref: tref,
                anchor: ScrollbackAnchor::BeforeLineId(120),
                limit: 2,
            },
        ),
        (
            2,
            Message::ScrollbackPage {
                terminal_ref: tref,
                total_lines: 20,
                offset_from_bottom: 10,
                history_epoch: 2,
                earliest_line_id: 101,
                first_line_id: 118,
                truncated_lines: 100,
                flags: ScrollbackPageFlags(
                    ScrollbackPageFlags::HAS_MORE_OLDER | ScrollbackPageFlags::HISTORY_TRUNCATED,
                ),
                cols: 15,
                rows: vec![sb_row0, sb_row1],
            },
        ),
        (
            3,
            Message::ScrollbackGet {
                terminal_ref: tref,
                anchor: ScrollbackAnchor::BeforeLineId(50),
                limit: 8,
            },
        ),
        (
            3,
            Message::ScrollbackPage {
                terminal_ref: tref,
                total_lines: 20,
                offset_from_bottom: 0,
                history_epoch: 2,
                earliest_line_id: 101,
                first_line_id: 0,
                truncated_lines: 100,
                flags: ScrollbackPageFlags(
                    ScrollbackPageFlags::HISTORY_TRUNCATED | ScrollbackPageFlags::ANCHOR_EVICTED,
                ),
                cols: 15,
                rows: vec![],
            },
        ),
        (
            0,
            Message::TerminalEvent {
                terminal_ref: tref,
                event_seq: 1,
                event: TerminalEvent::Bell,
            },
        ),
        (
            0,
            Message::TerminalEvent {
                terminal_ref: tref,
                event_seq: 2,
                event: TerminalEvent::Progress {
                    state: ProgressState::Normal,
                    percent: 80,
                },
            },
        ),
        (
            0,
            Message::TerminalEvent {
                terminal_ref: tref,
                event_seq: 3,
                event: TerminalEvent::ClipboardSet {
                    target: ClipboardTarget::Clipboard,
                    data: b"consent-owned-by-client".to_vec(),
                },
            },
        ),
        (
            0,
            Message::TerminalEvent {
                terminal_ref: tref,
                event_seq: 4,
                event: TerminalEvent::HyperlinkDefine {
                    hyperlink_id: 1,
                    uri: "https://example.com/link".into(),
                    id_param: Some("l1".into()),
                },
            },
        ),
        (
            0,
            Message::TerminalEvent {
                terminal_ref: tref,
                event_seq: 5,
                event: TerminalEvent::FocusChanged { focused: true },
            },
        ),
        (
            0,
            Message::TerminalEvent {
                terminal_ref: tref,
                event_seq: 6,
                event: TerminalEvent::MouseModeChanged {
                    tracking: MouseTrackingMode::AnyEvent,
                    sgr_encoding: true,
                },
            },
        ),
        (
            4,
            Message::Resync {
                terminal_ref: tref,
                last_seen_seq: 1,
            },
        ),
        (4, Message::Ok),
        (
            0,
            Message::GridSnapshot {
                terminal_ref: tref,
                frame_seq: 2,
                cols: 15,
                rows: 2,
                screen: ScreenKind::Normal,
                cursor: CursorState {
                    col: 0,
                    row: 0,
                    visible: true,
                    shape: CursorShape::Block,
                    blinking: false,
                },
                modes: TerminalModes(TerminalModes::AUTO_WRAP),
                title: "sb-ev".into(),
                scrollback_lines: 20,
                rows_data: vec![GridRow::blank(15); 2],
            },
        ),
    ];

    let mut wire = Vec::new();
    for (idx, (rid, msg)) in positive_msgs.iter().enumerate() {
        for f in msg
            .to_frames(*rid, DEFAULT_MAX_FRAME_PAYLOAD_LEN, (idx as u32) + 1)
            .unwrap()
        {
            wire.extend_from_slice(&f.encode_to_vec().unwrap());
        }
    }
    let (summary, decoded) = verify_fixture_bytes(&wire).expect("positive fixture must verify");
    assert_eq!(summary.events, 6);
    assert_eq!(summary.snapshots, 2);
    assert_eq!(decoded, positive_msgs);

    // 2. Negative binary fixture: non-monotonic event_seq (duplicate side effect across resync!)
    let mut bad_wire = wire.clone();
    let dup_ev = Message::TerminalEvent {
        terminal_ref: tref,
        event_seq: 6, // non-monotonic duplicate!
        event: TerminalEvent::Bell,
    };
    for f in dup_ev
        .to_frames(0, DEFAULT_MAX_FRAME_PAYLOAD_LEN, 999)
        .unwrap()
    {
        bad_wire.extend_from_slice(&f.encode_to_vec().unwrap());
    }
    assert!(
        verify_fixture_bytes(&bad_wire).is_err(),
        "non-monotonic duplicate event_seq must be rejected"
    );

    // 3. Negative binary fixture: ScrollbackPage claiming ALT_SCREEN_ACTIVE with non-empty rows
    let mut bad_alt_sb = Vec::new();
    let bad_sb_msg = Message::ScrollbackPage {
        terminal_ref: tref,
        total_lines: 1,
        offset_from_bottom: 0,
        history_epoch: 1,
        earliest_line_id: 1,
        first_line_id: 1,
        truncated_lines: 0,
        flags: ScrollbackPageFlags(ScrollbackPageFlags::ALT_SCREEN_ACTIVE),
        cols: 10,
        rows: vec![GridRow::blank(10)],
    };
    for f in bad_sb_msg
        .to_frames(1, DEFAULT_MAX_FRAME_PAYLOAD_LEN, 1)
        .unwrap()
    {
        bad_alt_sb.extend_from_slice(&f.encode_to_vec().unwrap());
    }
    assert!(verify_fixture_bytes(&bad_alt_sb).is_err());

    // 4. Unsupported-capability fixture check against MockServer: unnegotiated MOUSE/FOCUS/SCROLLBACK
    let sock = temp_socket_path("unsupported-caps-matrix");
    let server = MockServer::start(MockServerConfig {
        initial_terminals: 1,
        ..MockServerConfig::new(&sock)
    })
    .unwrap();
    let stream = connect_unix_stream(&sock).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut conn = FramedConn::new(stream);
    conn.send_message(
        1,
        &Message::Hello {
            client_min_version: PROTOCOL_VERSION_V1,
            client_max_version: PROTOCOL_VERSION_V1,
            capabilities: Capabilities(1u64 << 60), // unknown future bit only
            max_frame_payload_len: DEFAULT_MAX_FRAME_PAYLOAD_LEN,
            client_name: "downgrade-fixture".into(),
        },
    )
    .unwrap();
    match conn.recv_message().unwrap().1 {
        Message::Welcome {
            negotiated_capabilities,
            ..
        } => assert_eq!(negotiated_capabilities, Capabilities::NONE),
        other => panic!("expected WELCOME, got {other:?}"),
    }
    for (req_id, msg) in [
        (
            2u32,
            Message::ScrollbackGet {
                terminal_ref: TerminalRef::new(1001, 1),
                anchor: ScrollbackAnchor::OffsetFromBottom(0),
                limit: 4,
            },
        ),
        (
            3,
            Message::InputMouse {
                terminal_ref: TerminalRef::new(1001, 1),
                kind: MouseEventKind::Press,
                button: MouseButton::Left,
                col: 0,
                row: 0,
                modifiers: Modifiers::NONE,
            },
        ),
        (
            4,
            Message::InputFocus {
                terminal_ref: TerminalRef::new(1001, 1),
                focused: true,
            },
        ),
    ] {
        conn.send_message(req_id, &msg).unwrap();
        let (rid, err) = conn.recv_message().unwrap();
        assert_eq!(rid, req_id);
        assert!(matches!(
            err,
            Message::Error {
                code: ErrorCode::CapabilityNotNegotiated,
                ..
            }
        ));
    }
    server.shutdown();
}
