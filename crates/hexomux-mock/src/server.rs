use std::collections::HashMap;
use std::io::ErrorKind;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hexomux_proto::{
    bind_unix_listener, read_frame, write_frame, Capabilities, ErrorCode, FramedConn, Incarnation,
    Message, ProtocolError, SubscriptionPriority, TerminalId, TerminalRef, TerminalState,
    WaitStatus, DEFAULT_MAX_FRAME_PAYLOAD_LEN, MAX_FRAME_PAYLOAD_LEN, MAX_PASTE_LEN,
    MIN_FRAME_PAYLOAD_LEN, PROTOCOL_VERSION_V1,
};

use crate::synthetic::SyntheticTerminal;

/// Configuration for [`MockServer`].
#[derive(Debug, Clone)]
pub struct MockServerConfig {
    pub socket_path: PathBuf,
    pub initial_terminals: usize,
    pub fps: u16,
    pub cols: u16,
    pub rows: u16,
    pub seed: u64,
    pub max_frame_payload_len: u32,
}

impl MockServerConfig {
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.into(),
            initial_terminals: 16,
            fps: 30,
            cols: 80,
            rows: 24,
            seed: 1,
            max_frame_payload_len: DEFAULT_MAX_FRAME_PAYLOAD_LEN,
        }
    }
}

struct ServerState {
    terminals: HashMap<TerminalId, SyntheticTerminal>,
    next_terminal_id: u64,
    seed: u64,
    default_fps: u16,
    max_frame_payload_len: u32,
    server_instance_id: u64,
}

impl ServerState {
    fn new(config: &MockServerConfig) -> Self {
        let now_ms = unix_time_ms();
        let mut terminals = HashMap::with_capacity(config.initial_terminals);
        let base_id = 1000u64;
        for i in 0..config.initial_terminals {
            let tid = base_id + (i as u64) + 1;
            let term = SyntheticTerminal::new(
                tid,
                1,
                config.cols,
                config.rows,
                config.seed.wrapping_add(i as u64),
                now_ms,
            );
            terminals.insert(TerminalId(tid), term);
        }
        Self {
            terminals,
            next_terminal_id: base_id + (config.initial_terminals as u64) + 1,
            seed: config.seed,
            default_fps: config.fps.max(1),
            max_frame_payload_len: config
                .max_frame_payload_len
                .clamp(MIN_FRAME_PAYLOAD_LEN, MAX_FRAME_PAYLOAD_LEN),
            server_instance_id: now_ms ^ (config.seed.wrapping_mul(0x9E37_79B9_7F4A_7C15)),
        }
    }
}

#[derive(Debug, Clone)]
struct ClientSub {
    incarnation: Incarnation,
    priority: SubscriptionPriority,
    max_fps: u16,
    last_sent_seq: u64,
    last_sent_at: Instant,
    force_snapshot: bool,
}

/// Standalone Wire Protocol v1 mock server listening on a Unix domain socket.
pub struct MockServer {
    socket_path: PathBuf,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
    ticker_thread: Option<JoinHandle<()>>,
}

impl MockServer {
    /// Bind the Unix domain socket (`0o600`), spawn the synthetic simulation ticker and
    /// accept loop, and begin serving Wire Protocol v1 clients.
    pub fn start(config: MockServerConfig) -> Result<Self, ProtocolError> {
        hexomux_proto::validate_grid_dims(config.cols, config.rows)?;
        let listener = bind_unix_listener(&config.socket_path)?;
        listener.set_nonblocking(true)?;

        let stop = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(ServerState::new(&config)));

        // Background simulation ticker advancing all running terminals at `config.fps`
        let ticker_stop = Arc::clone(&stop);
        let ticker_state = Arc::clone(&state);
        let tick_interval = Duration::from_millis((1000 / u64::from(config.fps.max(1))).max(2));
        let ticker_thread = thread::spawn(move || {
            while !ticker_stop.load(Ordering::Relaxed) {
                thread::sleep(tick_interval);
                if ticker_stop.load(Ordering::Relaxed) {
                    break;
                }
                let mut guard = ticker_state.lock().unwrap_or_else(|e| e.into_inner());
                for term in guard.terminals.values_mut() {
                    term.advance_tick();
                }
            }
        });

        // Accept loop spawning a handler per connected client
        let accept_stop = Arc::clone(&stop);
        let accept_state = Arc::clone(&state);
        let accept_thread = thread::spawn(move || {
            let mut client_handles: Vec<JoinHandle<()>> = Vec::new();
            while !accept_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _addr)) => {
                        let c_stop = Arc::clone(&accept_stop);
                        let c_state = Arc::clone(&accept_state);
                        client_handles.push(thread::spawn(move || {
                            handle_client(stream, c_state, c_stop);
                        }));
                    }
                    Err(err) if err.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => {
                        if accept_stop.load(Ordering::Relaxed) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                }
                // Reap finished client threads periodically
                client_handles.retain(|h| !h.is_finished());
            }
            for handle in client_handles {
                let _ = handle.join();
            }
        });

        Ok(Self {
            socket_path: config.socket_path,
            stop,
            accept_thread: Some(accept_thread),
            ticker_thread: Some(ticker_thread),
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Gracefully stop the server, join background threads, and unlink the socket file.
    pub fn shutdown(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.ticker_thread.take() {
            let _ = h.join();
        }
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn send_handshake_error(stream: &mut UnixStream, request_id: u32, code: ErrorCode, msg: String) {
    let err = Message::Error {
        code,
        terminal_ref: None,
        message: msg,
    };
    if let Ok(frames) = err.to_frames(request_id, DEFAULT_MAX_FRAME_PAYLOAD_LEN, 1) {
        for f in &frames {
            let _ = write_frame(stream, f, DEFAULT_MAX_FRAME_PAYLOAD_LEN);
        }
    }
}

fn handle_client(
    mut stream: UnixStream,
    state: Arc<Mutex<ServerState>>,
    server_stop: Arc<AtomicBool>,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    // 1. Handshake: must begin with a valid v1 HELLO frame
    let first_frame = match read_frame(&mut stream, MAX_FRAME_PAYLOAD_LEN) {
        Ok(f) => f,
        Err(ProtocolError::UnsupportedVersion { found, .. }) => {
            send_handshake_error(
                &mut stream,
                0,
                ErrorCode::UnsupportedVersion,
                format!("unsupported wire protocol version {found}; server supports v{PROTOCOL_VERSION_V1}"),
            );
            return;
        }
        Err(err) => {
            send_handshake_error(&mut stream, 0, ErrorCode::InvalidFrame, err.to_string());
            return;
        }
    };

    let req_id = first_frame.header.request_id;
    let mut reassembler = hexomux_proto::FragmentReassembler::new();
    let reassembled = match reassembler.push(first_frame) {
        Ok(Some(r)) => r,
        _ => {
            send_handshake_error(
                &mut stream,
                req_id,
                ErrorCode::InvalidFrame,
                "HELLO must be sent as a single unfragmented frame".into(),
            );
            return;
        }
    };
    let (_, first_msg) = match Message::from_reassembled(&reassembled) {
        Ok(m) => m,
        Err(err) => {
            send_handshake_error(
                &mut stream,
                req_id,
                ErrorCode::InvalidFrame,
                err.to_string(),
            );
            return;
        }
    };

    let (client_min, client_max, client_caps, client_max_frame) = match first_msg {
        Message::Hello {
            client_min_version,
            client_max_version,
            capabilities,
            max_frame_payload_len,
            ..
        } => (
            client_min_version,
            client_max_version,
            capabilities,
            max_frame_payload_len,
        ),
        _ => {
            send_handshake_error(
                &mut stream,
                req_id,
                ErrorCode::InvalidOpcode,
                "expected HELLO as first message".into(),
            );
            return;
        }
    };

    if client_min > client_max
        || PROTOCOL_VERSION_V1 < client_min
        || PROTOCOL_VERSION_V1 > client_max
    {
        send_handshake_error(
            &mut stream,
            req_id,
            ErrorCode::UnsupportedVersion,
            format!(
                "version range {client_min}..={client_max} does not include v{PROTOCOL_VERSION_V1}"
            ),
        );
        return;
    }

    let (server_max_frame, server_instance_id, default_fps) = {
        let guard = state.lock().unwrap_or_else(|e| e.into_inner());
        (
            guard.max_frame_payload_len,
            guard.server_instance_id,
            guard.default_fps,
        )
    };

    let negotiated_caps = client_caps.intersect(Capabilities::ALL_V1);
    let negotiated_max_frame = client_max_frame
        .min(server_max_frame)
        .clamp(MIN_FRAME_PAYLOAD_LEN, MAX_FRAME_PAYLOAD_LEN);

    let welcome = Message::Welcome {
        negotiated_version: PROTOCOL_VERSION_V1,
        server_capabilities: Capabilities::ALL_V1,
        negotiated_capabilities: negotiated_caps,
        max_frame_payload_len: negotiated_max_frame,
        max_paste_len: MAX_PASTE_LEN as u32,
        server_name: "hexomux-mock-server".into(),
        server_instance_id,
    };

    let write_stream = match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };

    // Short read timeout allows responsive shutdown checking in reader loop
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));

    let mut reader_conn = FramedConn::new(stream);
    reader_conn.set_max_frame_payload(negotiated_max_frame);

    let mut writer_conn = FramedConn::new(write_stream);
    writer_conn.set_max_frame_payload(negotiated_max_frame);

    if writer_conn.send_message(req_id, &welcome).is_err() {
        return;
    }

    let client_closed = Arc::new(AtomicBool::new(false));
    let subs: Arc<Mutex<HashMap<TerminalId, ClientSub>>> = Arc::new(Mutex::new(HashMap::new()));
    let (tx, rx) = mpsc::channel::<(u32, Message)>();

    // Writer thread: prioritizes control replies, then streams subscribed grid frames
    let w_stop = Arc::clone(&server_stop);
    let w_closed = Arc::clone(&client_closed);
    let w_state = Arc::clone(&state);
    let w_subs = Arc::clone(&subs);
    let writer_handle = thread::spawn(move || {
        writer_loop(
            writer_conn,
            rx,
            w_state,
            w_subs,
            default_fps,
            w_stop,
            w_closed,
        );
    });

    // Reader loop: processes client requests concurrently with outbound streaming
    while !server_stop.load(Ordering::Relaxed) && !client_closed.load(Ordering::Relaxed) {
        match reader_conn.recv_message() {
            Ok((request_id, msg)) => {
                handle_request(
                    request_id,
                    msg,
                    negotiated_caps,
                    default_fps,
                    &state,
                    &subs,
                    &tx,
                );
            }
            Err(ProtocolError::Io(ref err))
                if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                continue;
            }
            Err(ProtocolError::Io(_)) => {
                // Peer disconnected or closed stream
                break;
            }
            Err(err) => {
                let _ = tx.send((
                    0,
                    Message::Error {
                        code: ErrorCode::InvalidFrame,
                        terminal_ref: None,
                        message: err.to_string(),
                    },
                ));
                break;
            }
        }
    }

    client_closed.store(true, Ordering::SeqCst);
    let _ = writer_handle.join();
}

fn writer_loop(
    mut conn: FramedConn<UnixStream>,
    rx: Receiver<(u32, Message)>,
    state: Arc<Mutex<ServerState>>,
    subs: Arc<Mutex<HashMap<TerminalId, ClientSub>>>,
    default_fps: u16,
    server_stop: Arc<AtomicBool>,
    client_closed: Arc<AtomicBool>,
) {
    while !server_stop.load(Ordering::Relaxed) && !client_closed.load(Ordering::Relaxed) {
        let mut did_work = false;

        // 1. Always drain control / request responses first (zero head-of-line blocking for PING/INPUT/lifecycle)
        loop {
            match rx.try_recv() {
                Ok((req_id, msg)) => {
                    did_work = true;
                    if conn.send_message(req_id, &msg).is_err() {
                        client_closed.store(true, Ordering::SeqCst);
                        return;
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    client_closed.store(true, Ordering::SeqCst);
                    return;
                }
            }
        }

        // 2. Collect due frames for active subscriptions ordered by priority (High -> Normal -> Low)
        let now = Instant::now();
        let mut due_frames: Vec<(SubscriptionPriority, TerminalId, u64, Incarnation, Message)> =
            Vec::new();

        {
            let subs_guard = subs.lock().unwrap_or_else(|e| e.into_inner());
            if !subs_guard.is_empty() {
                let state_guard = state.lock().unwrap_or_else(|e| e.into_inner());
                for (&tid, sub) in subs_guard.iter() {
                    if sub.priority == SubscriptionPriority::Paused {
                        continue;
                    }
                    let eff_fps = if sub.max_fps == 0 {
                        default_fps
                    } else {
                        sub.max_fps
                    }
                    .max(1);
                    let min_interval = Duration::from_millis((1000 / u64::from(eff_fps)).max(1));
                    if !sub.force_snapshot && now.duration_since(sub.last_sent_at) < min_interval {
                        continue;
                    }
                    if let Some(term) = state_guard.terminals.get(&tid) {
                        let base_seq = if sub.force_snapshot
                            || sub.incarnation != term.terminal_ref.incarnation
                        {
                            0
                        } else {
                            sub.last_sent_seq
                        };
                        if let Some(frame_msg) = term.frame_for_subscriber(base_seq) {
                            due_frames.push((
                                sub.priority,
                                tid,
                                term.frame_seq,
                                term.terminal_ref.incarnation,
                                frame_msg,
                            ));
                        }
                    }
                }
            }
        }

        if !due_frames.is_empty() {
            due_frames.sort_by_key(|(prio, tid, _, _, _)| (*prio, *tid));
            for (_prio, tid, seq, inc, msg) in due_frames {
                // Re-check control queue between grid frames to keep interactive responses snappy
                while let Ok((req_id, ctrl)) = rx.try_recv() {
                    if conn.send_message(req_id, &ctrl).is_err() {
                        client_closed.store(true, Ordering::SeqCst);
                        return;
                    }
                }

                if conn.send_message(0, &msg).is_err() {
                    client_closed.store(true, Ordering::SeqCst);
                    return;
                }
                did_work = true;

                let mut subs_guard = subs.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(sub) = subs_guard.get_mut(&tid) {
                    sub.incarnation = inc;
                    sub.last_sent_seq = seq;
                    sub.last_sent_at = Instant::now();
                    sub.force_snapshot = false;
                }
            }
        }

        if !did_work {
            // Brief sleep or block on control channel for 4ms
            match rx.recv_timeout(Duration::from_millis(4)) {
                Ok((req_id, msg)) => {
                    if conn.send_message(req_id, &msg).is_err() {
                        client_closed.store(true, Ordering::SeqCst);
                        return;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    client_closed.store(true, Ordering::SeqCst);
                    return;
                }
            }
        }
    }
}

fn validate_ref(
    terminals: &mut HashMap<TerminalId, SyntheticTerminal>,
    tref: TerminalRef,
) -> Result<&mut SyntheticTerminal, (ErrorCode, String)> {
    let Some(term) = terminals.get_mut(&tref.terminal_id) else {
        return Err((
            ErrorCode::TerminalNotFound,
            format!("terminal {} not found", tref.terminal_id.0),
        ));
    };
    if term.terminal_ref.incarnation != tref.incarnation {
        return Err((
            ErrorCode::IncarnationMismatch,
            format!(
                "incarnation mismatch for terminal {}: expected {}, got {}",
                tref.terminal_id.0, term.terminal_ref.incarnation.0, tref.incarnation.0
            ),
        ));
    }
    Ok(term)
}

fn send_err(
    tx: &Sender<(u32, Message)>,
    request_id: u32,
    code: ErrorCode,
    terminal_ref: Option<TerminalRef>,
    message: String,
) {
    let _ = tx.send((
        request_id,
        Message::Error {
            code,
            terminal_ref,
            message,
        },
    ));
}

fn handle_request(
    request_id: u32,
    msg: Message,
    negotiated_caps: Capabilities,
    default_fps: u16,
    state: &Arc<Mutex<ServerState>>,
    subs: &Arc<Mutex<HashMap<TerminalId, ClientSub>>>,
    tx: &Sender<(u32, Message)>,
) {
    // Enforce capability gating on all capability-gated opcodes
    let req_cap = msg.required_capability();
    if !req_cap.is_empty() && !negotiated_caps.contains(req_cap) {
        send_err(
            tx,
            request_id,
            ErrorCode::CapabilityNotNegotiated,
            None,
            format!(
                "opcode {:?} requires capability mask 0x{:x}, which was not negotiated",
                msg.opcode(),
                req_cap.0
            ),
        );
        return;
    }

    match msg {
        Message::Ping {
            nonce,
            timestamp_us,
        } => {
            let _ = tx.send((
                request_id,
                Message::Pong {
                    nonce,
                    timestamp_us,
                },
            ));
        }
        Message::TerminalList => {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let mut list: Vec<_> = guard
                .terminals
                .values()
                .map(SyntheticTerminal::info)
                .collect();
            list.sort_by_key(|info| info.terminal_ref.terminal_id);
            let _ = tx.send((
                request_id,
                Message::TerminalListResponse { terminals: list },
            ));
        }
        Message::TerminalCreate { cols, rows, .. } => {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let tid = guard.next_terminal_id;
            guard.next_terminal_id += 1;
            let term = SyntheticTerminal::new(tid, 1, cols, rows, guard.seed ^ tid, unix_time_ms());
            let info = term.info();
            guard.terminals.insert(TerminalId(tid), term);
            let _ = tx.send((request_id, Message::TerminalCreateResponse { info }));
        }
        Message::TerminalClose { terminal_ref, .. } => {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            match validate_ref(&mut guard.terminals, terminal_ref) {
                Ok(_) => {
                    guard.terminals.remove(&terminal_ref.terminal_id);
                    let mut s_guard = subs.lock().unwrap_or_else(|e| e.into_inner());
                    s_guard.remove(&terminal_ref.terminal_id);
                    let _ = tx.send((request_id, Message::Ok));
                }
                Err((code, detail)) => send_err(tx, request_id, code, Some(terminal_ref), detail),
            }
        }
        Message::TerminalRespawn { terminal_ref, .. } => {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            match validate_ref(&mut guard.terminals, terminal_ref) {
                Ok(term) => {
                    term.respawn();
                    let info = term.info();
                    let mut s_guard = subs.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(sub) = s_guard.get_mut(&terminal_ref.terminal_id) {
                        sub.incarnation = info.terminal_ref.incarnation;
                        sub.last_sent_seq = 0;
                        sub.force_snapshot = true;
                    }
                    let _ = tx.send((request_id, Message::TerminalRespawnResponse { info }));
                }
                Err((code, detail)) => send_err(tx, request_id, code, Some(terminal_ref), detail),
            }
        }
        Message::TerminalSignal {
            terminal_ref,
            signal,
        } => {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            match validate_ref(&mut guard.terminals, terminal_ref) {
                Ok(term) => {
                    term.apply_signal(signal);
                    let new_state = term.state;
                    let _ = tx.send((request_id, Message::Ok));
                    if !matches!(new_state, TerminalState::Running) {
                        let _ = tx.send((
                            0,
                            Message::TerminalStateChanged {
                                terminal_ref,
                                state: new_state,
                            },
                        ));
                    }
                }
                Err((code, detail)) => send_err(tx, request_id, code, Some(terminal_ref), detail),
            }
        }
        Message::TerminalWait {
            terminal_ref,
            timeout_ms: _,
        } => {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            match validate_ref(&mut guard.terminals, terminal_ref) {
                Ok(term) => {
                    let status = match term.state {
                        TerminalState::Running => WaitStatus::Running,
                        TerminalState::Exited { exit_code, signal } => {
                            WaitStatus::Exited { exit_code, signal }
                        }
                        TerminalState::Restorable => WaitStatus::Exited {
                            exit_code: None,
                            signal: None,
                        },
                    };
                    let _ = tx.send((
                        request_id,
                        Message::TerminalWaitResponse {
                            terminal_ref,
                            status,
                        },
                    ));
                }
                Err((code, detail)) => send_err(tx, request_id, code, Some(terminal_ref), detail),
            }
        }
        Message::Subscribe {
            terminal_id,
            incarnation,
            priority,
            max_fps,
            flags,
        } => {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(term) = guard.terminals.get(&terminal_id) else {
                send_err(
                    tx,
                    request_id,
                    ErrorCode::TerminalNotFound,
                    None,
                    format!("terminal {} not found", terminal_id.0),
                );
                return;
            };
            if let Some(req_inc) = incarnation {
                if req_inc != term.terminal_ref.incarnation {
                    send_err(
                        tx,
                        request_id,
                        ErrorCode::IncarnationMismatch,
                        Some(term.terminal_ref),
                        format!(
                            "incarnation mismatch: current is {}, requested {}",
                            term.terminal_ref.incarnation.0, req_inc.0
                        ),
                    );
                    return;
                }
            }
            let effective_fps = if max_fps == 0 { default_fps } else { max_fps };
            let tref = term.terminal_ref;
            let initial_snap = if flags.requests_snapshot() {
                Some((term.frame_seq, term.snapshot_message()))
            } else {
                None
            };
            drop(guard);

            let mut s_guard = subs.lock().unwrap_or_else(|e| e.into_inner());
            let initial_seq = initial_snap.as_ref().map_or(0, |(seq, _)| *seq);
            s_guard.insert(
                terminal_id,
                ClientSub {
                    incarnation: tref.incarnation,
                    priority,
                    max_fps: effective_fps,
                    last_sent_seq: initial_seq,
                    last_sent_at: Instant::now(),
                    force_snapshot: initial_snap.is_none(),
                },
            );
            drop(s_guard);

            let _ = tx.send((
                request_id,
                Message::SubscribeResponse {
                    terminal_ref: tref,
                    priority,
                    effective_max_fps: effective_fps,
                },
            ));
            if let Some((_, snap)) = initial_snap {
                let _ = tx.send((0, snap));
            }
        }
        Message::Unsubscribe { terminal_id } => {
            let mut s_guard = subs.lock().unwrap_or_else(|e| e.into_inner());
            s_guard.remove(&terminal_id);
            let _ = tx.send((request_id, Message::Ok));
        }
        Message::Resync { terminal_ref, .. } => {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            match validate_ref(&mut guard.terminals, terminal_ref) {
                Ok(term) => {
                    let seq = term.frame_seq;
                    let snap = term.snapshot_message();
                    drop(guard);

                    let mut s_guard = subs.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(sub) = s_guard.get_mut(&terminal_ref.terminal_id) {
                        sub.last_sent_seq = seq;
                        sub.last_sent_at = Instant::now();
                        sub.force_snapshot = false;
                    }
                    drop(s_guard);

                    let _ = tx.send((request_id, Message::Ok));
                    let _ = tx.send((0, snap));
                }
                Err((code, detail)) => send_err(tx, request_id, code, Some(terminal_ref), detail),
            }
        }
        Message::SetPriority {
            terminal_id,
            priority,
            max_fps,
        } => {
            let mut s_guard = subs.lock().unwrap_or_else(|e| e.into_inner());
            let Some(sub) = s_guard.get_mut(&terminal_id) else {
                send_err(
                    tx,
                    request_id,
                    ErrorCode::TerminalNotFound,
                    None,
                    format!("not subscribed to terminal {}", terminal_id.0),
                );
                return;
            };
            let was_paused = sub.priority == SubscriptionPriority::Paused;
            sub.priority = priority;
            sub.max_fps = if max_fps == 0 { default_fps } else { max_fps };
            if was_paused && priority != SubscriptionPriority::Paused {
                sub.force_snapshot = true;
            }
            let _ = tx.send((request_id, Message::Ok));
        }
        Message::InputText { terminal_ref, text } => {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            match validate_ref(&mut guard.terminals, terminal_ref) {
                Ok(term) => {
                    if !matches!(term.state, TerminalState::Running) {
                        send_err(
                            tx,
                            request_id,
                            ErrorCode::TerminalExited,
                            Some(terminal_ref),
                            "terminal has exited".into(),
                        );
                        return;
                    }
                    term.apply_input_text(&text);
                    let _ = tx.send((request_id, Message::Ok));
                }
                Err((code, detail)) => send_err(tx, request_id, code, Some(terminal_ref), detail),
            }
        }
        Message::InputKey {
            terminal_ref,
            key,
            modifiers,
            ..
        } => {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            match validate_ref(&mut guard.terminals, terminal_ref) {
                Ok(term) => {
                    if !matches!(term.state, TerminalState::Running) {
                        send_err(
                            tx,
                            request_id,
                            ErrorCode::TerminalExited,
                            Some(terminal_ref),
                            "terminal has exited".into(),
                        );
                        return;
                    }
                    term.apply_input_key(key, modifiers);
                    let _ = tx.send((request_id, Message::Ok));
                }
                Err((code, detail)) => send_err(tx, request_id, code, Some(terminal_ref), detail),
            }
        }
        Message::InputPaste { terminal_ref, data } => {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            match validate_ref(&mut guard.terminals, terminal_ref) {
                Ok(term) => {
                    if !matches!(term.state, TerminalState::Running) {
                        send_err(
                            tx,
                            request_id,
                            ErrorCode::TerminalExited,
                            Some(terminal_ref),
                            "terminal has exited".into(),
                        );
                        return;
                    }
                    term.apply_input_paste(&data);
                    let _ = tx.send((request_id, Message::Ok));
                }
                Err((code, detail)) => send_err(tx, request_id, code, Some(terminal_ref), detail),
            }
        }
        Message::InputRaw {
            terminal_ref,
            bytes,
        } => {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            match validate_ref(&mut guard.terminals, terminal_ref) {
                Ok(term) => {
                    if !matches!(term.state, TerminalState::Running) {
                        send_err(
                            tx,
                            request_id,
                            ErrorCode::TerminalExited,
                            Some(terminal_ref),
                            "terminal has exited".into(),
                        );
                        return;
                    }
                    term.apply_input_paste(&bytes);
                    let _ = tx.send((request_id, Message::Ok));
                }
                Err((code, detail)) => send_err(tx, request_id, code, Some(terminal_ref), detail),
            }
        }
        Message::Resize {
            terminal_ref,
            cols,
            rows,
            ..
        } => {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            match validate_ref(&mut guard.terminals, terminal_ref) {
                Ok(term) => {
                    term.resize(cols, rows);
                    let _ = tx.send((request_id, Message::Ok));
                }
                Err((code, detail)) => send_err(tx, request_id, code, Some(terminal_ref), detail),
            }
        }
        Message::ScrollbackGet {
            terminal_ref,
            anchor,
            limit,
        } => {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            match validate_ref(&mut guard.terminals, terminal_ref) {
                Ok(term) => {
                    let page = term.scrollback_page(anchor, limit);
                    let _ = tx.send((request_id, page));
                }
                Err((code, detail)) => send_err(tx, request_id, code, Some(terminal_ref), detail),
            }
        }
        Message::InputMouse { terminal_ref, .. } | Message::InputFocus { terminal_ref, .. } => {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            match validate_ref(&mut guard.terminals, terminal_ref) {
                Ok(_) => {
                    let _ = tx.send((request_id, Message::Ok));
                }
                Err((code, detail)) => send_err(tx, request_id, code, Some(terminal_ref), detail),
            }
        }
        other => {
            send_err(
                tx,
                request_id,
                ErrorCode::InvalidOpcode,
                None,
                format!("unexpected client opcode {:?}", other.opcode()),
            );
        }
    }
}
