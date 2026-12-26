use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use hexomux_proto::{
    connect_unix_stream, Capabilities, FramedConn, KeyCode, KeyEventKind, Message, Modifiers,
    SubscribeFlags, SubscriptionPriority, TerminalId, TerminalRef, DEFAULT_MAX_FRAME_PAYLOAD_LEN,
    PROTOCOL_VERSION_V1,
};

/// Configuration for the standalone smoke decoder client.
#[derive(Debug, Clone)]
pub struct SmokeClientConfig {
    pub socket_path: PathBuf,
    /// Stop after decoding at least this many grid frames (`GridSnapshot` + `GridUpdate`).
    pub target_grid_frames: usize,
    /// Maximum number of terminals to subscribe to (`0` = all listed terminals).
    pub subscribe_limit: usize,
    /// Send interactive `INPUT_TEXT` + `INPUT_KEY` to the first subscribed terminal.
    pub send_input: bool,
    /// Request a page of scrollback history from the first subscribed terminal.
    pub request_scrollback: bool,
    pub max_frame_payload_len: u32,
    pub timeout: Duration,
}

impl SmokeClientConfig {
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.into(),
            target_grid_frames: 32,
            subscribe_limit: 0,
            send_input: true,
            request_scrollback: true,
            max_frame_payload_len: DEFAULT_MAX_FRAME_PAYLOAD_LEN,
            timeout: Duration::from_secs(10),
        }
    }
}

/// Summary report emitted by [`run_smoke_client`].
#[derive(Debug, Clone)]
pub struct SmokeReport {
    pub server_name: String,
    pub negotiated_version: u16,
    pub negotiated_capabilities: Capabilities,
    pub negotiated_max_frame_payload: u32,
    pub terminals_listed: usize,
    pub terminals_subscribed: usize,
    pub unique_terminals_snapped: usize,
    pub snapshots_received: usize,
    pub updates_received: usize,
    pub ping_rtt_us: u64,
    pub scrollback_rows_read: usize,
}

/// Connect to a Wire Protocol v1 server, exercise control + streaming, and verify all decoded frames.
pub fn run_smoke_client(config: &SmokeClientConfig) -> Result<SmokeReport, String> {
    let stream = connect_unix_stream(&config.socket_path)
        .map_err(|e| format!("connect {}: {e}", config.socket_path.display()))?;
    stream
        .set_read_timeout(Some(config.timeout))
        .map_err(|e| format!("set_read_timeout: {e}"))?;
    stream
        .set_write_timeout(Some(config.timeout))
        .map_err(|e| format!("set_write_timeout: {e}"))?;

    let mut conn = FramedConn::new(stream);
    conn.set_max_frame_payload(config.max_frame_payload_len);

    // 1. Handshake
    let mut next_req = 1u32;
    let hello_req = next_req;
    next_req += 1;
    conn.send_message(
        hello_req,
        &Message::Hello {
            client_min_version: PROTOCOL_VERSION_V1,
            client_max_version: PROTOCOL_VERSION_V1,
            capabilities: Capabilities::ALL_V1,
            max_frame_payload_len: config.max_frame_payload_len,
            client_name: "hexomux-smoke-client".into(),
        },
    )
    .map_err(|e| format!("send HELLO: {e}"))?;

    let (resp_id, welcome_msg) = conn
        .recv_message()
        .map_err(|e| format!("recv WELCOME: {e}"))?;
    if resp_id != hello_req {
        return Err(format!(
            "WELCOME request_id mismatch: {resp_id} != {hello_req}"
        ));
    }
    let (server_name, negotiated_version, negotiated_capabilities, negotiated_max_frame_payload) =
        match welcome_msg {
            Message::Welcome {
                negotiated_version,
                negotiated_capabilities,
                max_frame_payload_len,
                server_name,
                ..
            } => (
                server_name,
                negotiated_version,
                negotiated_capabilities,
                max_frame_payload_len,
            ),
            other => return Err(format!("expected WELCOME, got {other:?}")),
        };
    conn.set_max_frame_payload(negotiated_max_frame_payload);

    // 2. Ping / Pong latency check
    let ping_req = next_req;
    next_req += 1;
    let ping_start = Instant::now();
    conn.send_message(
        ping_req,
        &Message::Ping {
            nonce: 0x55AA_1234,
            timestamp_us: 1,
        },
    )
    .map_err(|e| format!("send PING: {e}"))?;
    let (pong_id, pong_msg) = conn.recv_message().map_err(|e| format!("recv PONG: {e}"))?;
    let ping_rtt_us = ping_start.elapsed().as_micros() as u64;
    if pong_id != ping_req {
        return Err(format!("PONG request_id mismatch: {pong_id} != {ping_req}"));
    }
    match pong_msg {
        Message::Pong {
            nonce: 0x55AA_1234, ..
        } => {}
        other => return Err(format!("expected PONG, got {other:?}")),
    }

    // 3. List terminals
    let list_req = next_req;
    next_req += 1;
    conn.send_message(list_req, &Message::TerminalList)
        .map_err(|e| format!("send TERMINAL_LIST: {e}"))?;
    let (list_resp_id, list_msg) = conn
        .recv_message()
        .map_err(|e| format!("recv TERMINAL_LIST_RESPONSE: {e}"))?;
    if list_resp_id != list_req {
        return Err(format!(
            "LIST request_id mismatch: {list_resp_id} != {list_req}"
        ));
    }
    let terminals = match list_msg {
        Message::TerminalListResponse { terminals } => terminals,
        other => return Err(format!("expected TERMINAL_LIST_RESPONSE, got {other:?}")),
    };
    let terminals_listed = terminals.len();
    if terminals_listed == 0 {
        return Err("server returned 0 terminals".into());
    }

    let to_sub = if config.subscribe_limit == 0 {
        terminals.len()
    } else {
        config.subscribe_limit.min(terminals.len())
    };

    // 4. Optional scrollback check before starting firehose subscriptions
    let mut scrollback_rows_read = 0usize;
    if config.request_scrollback && negotiated_capabilities.contains(Capabilities::SCROLLBACK) {
        let sb_req = next_req;
        next_req += 1;
        conn.send_message(
            sb_req,
            &Message::ScrollbackGet {
                terminal_ref: terminals[0].terminal_ref,
                anchor: hexomux_proto::ScrollbackAnchor::OffsetFromBottom(0),
                limit: 16,
            },
        )
        .map_err(|e| format!("send SCROLLBACK_GET: {e}"))?;
        let (sb_id, sb_msg) = conn
            .recv_message()
            .map_err(|e| format!("recv SCROLLBACK_PAGE: {e}"))?;
        if sb_id != sb_req {
            return Err(format!(
                "SCROLLBACK request_id mismatch: {sb_id} != {sb_req}"
            ));
        }
        match sb_msg {
            Message::ScrollbackPage { rows, .. } => scrollback_rows_read = rows.len(),
            other => return Err(format!("expected SCROLLBACK_PAGE, got {other:?}")),
        }
    }

    // 5. Subscribe to target terminals (first terminal gets High priority, rest Normal)
    let mut subscribed_ids = HashSet::with_capacity(to_sub);
    let mut pending_sub_reqs = HashSet::with_capacity(to_sub);
    for (idx, info) in terminals.iter().take(to_sub).enumerate() {
        let req_id = next_req;
        next_req += 1;
        pending_sub_reqs.insert(req_id);
        subscribed_ids.insert(info.terminal_ref.terminal_id);
        let prio = if idx == 0 {
            SubscriptionPriority::High
        } else {
            SubscriptionPriority::Normal
        };
        conn.send_message(
            req_id,
            &Message::Subscribe {
                terminal_id: info.terminal_ref.terminal_id,
                incarnation: Some(info.terminal_ref.incarnation),
                priority: prio,
                max_fps: 0,
                flags: SubscribeFlags(SubscribeFlags::REQUEST_INITIAL_SNAPSHOT),
            },
        )
        .map_err(|e| format!("send SUBSCRIBE: {e}"))?;
    }

    // 6. Optional interactive input on terminal 0
    if config.send_input {
        let tref = terminals[0].terminal_ref;
        let r1 = next_req;
        next_req += 1;
        conn.send_message(
            r1,
            &Message::InputText {
                terminal_ref: tref,
                text: "smoke-ping".into(),
            },
        )
        .map_err(|e| format!("send INPUT_TEXT: {e}"))?;

        let r2 = next_req;
        let _ = next_req;
        conn.send_message(
            r2,
            &Message::InputKey {
                terminal_ref: tref,
                key: KeyCode::Enter,
                modifiers: Modifiers::NONE,
                event_kind: KeyEventKind::Press,
            },
        )
        .map_err(|e| format!("send INPUT_KEY: {e}"))?;
    }

    // 7. Decode and validate incoming snapshots & dirty-row updates
    let deadline = Instant::now() + config.timeout;
    let mut last_seq: HashMap<TerminalRef, (u64, u16, u16)> = HashMap::new();
    let mut snapped_terminals: HashSet<TerminalId> = HashSet::new();
    let mut snapshots_received = 0usize;
    let mut updates_received = 0usize;

    while (snapshots_received + updates_received) < config.target_grid_frames
        || snapped_terminals.len() < subscribed_ids.len()
    {
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for frames (snapshots={snapshots_received}, updates={updates_received}, snapped_terms={}/{})",
                snapped_terminals.len(),
                subscribed_ids.len()
            ));
        }

        let (req_id, msg) = conn
            .recv_message()
            .map_err(|e| format!("recv frame: {e}"))?;
        match msg {
            Message::SubscribeResponse { .. } => {
                pending_sub_reqs.remove(&req_id);
            }
            Message::Ok => {}
            Message::Error { code, message, .. } => {
                return Err(format!("server returned Error({code:?}): {message}"));
            }
            Message::GridSnapshot {
                terminal_ref,
                frame_seq,
                cols,
                rows,
                cursor,
                rows_data,
                ..
            } => {
                if rows_data.len() != usize::from(rows) {
                    return Err("snapshot row count mismatch".into());
                }
                if cursor.col >= cols || cursor.row >= rows {
                    return Err("snapshot cursor out of bounds".into());
                }
                if let Some((prev, _, _)) = last_seq.get(&terminal_ref) {
                    if frame_seq <= *prev {
                        return Err(format!(
                            "non-monotonic snapshot frame_seq {frame_seq} <= {prev}"
                        ));
                    }
                }
                last_seq.insert(terminal_ref, (frame_seq, cols, rows));
                snapped_terminals.insert(terminal_ref.terminal_id);
                snapshots_received += 1;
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
                let Some((prev_seq, prev_cols, prev_rows)) = last_seq.get(&terminal_ref) else {
                    return Err(format!(
                        "received GridUpdate for {:?} before initial GridSnapshot",
                        terminal_ref
                    ));
                };
                if base_seq != *prev_seq {
                    return Err(format!(
                        "GridUpdate base_seq {base_seq} != prev frame_seq {prev_seq} for {:?}",
                        terminal_ref
                    ));
                }
                if cols != *prev_cols || rows != *prev_rows {
                    return Err("GridUpdate grid dims changed without GridSnapshot".into());
                }
                if cursor.col >= cols || cursor.row >= rows {
                    return Err("GridUpdate cursor out of bounds".into());
                }
                for dirty in &dirty_rows {
                    if dirty.row_index >= rows || dirty.row.cells.len() != usize::from(cols) {
                        return Err("GridUpdate dirty row out of bounds".into());
                    }
                }
                last_seq.insert(terminal_ref, (frame_seq, cols, rows));
                updates_received += 1;
            }
            _ => {}
        }
    }

    Ok(SmokeReport {
        server_name,
        negotiated_version,
        negotiated_capabilities,
        negotiated_max_frame_payload,
        terminals_listed,
        terminals_subscribed: to_sub,
        unique_terminals_snapped: snapped_terminals.len(),
        snapshots_received,
        updates_received,
        ping_rtt_us,
        scrollback_rows_read,
    })
}
