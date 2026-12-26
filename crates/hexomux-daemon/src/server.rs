use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hexomux_proto::{
    bind_unix_listener, validate_grid_dims, Capabilities, ErrorCode, FragmentReassembler, Frame,
    FrameHeader, Incarnation, Message, ProtocolError, SubscribeFlags, SubscriptionPriority,
    TerminalId, TerminalInfo, TerminalModes, TerminalRef, TerminalState, WaitStatus,
    DEFAULT_MAX_FRAME_PAYLOAD_LEN, FRAME_HEADER_LEN, MAX_FRAME_PAYLOAD_LEN, MAX_PASTE_LEN,
    MIN_FRAME_PAYLOAD_LEN, PROTOCOL_VERSION_V1,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot, Notify};

use crate::manifest::{split_labels_from_env, Manifest, TerminalDescriptor};
use crate::shard::{
    ScrollbackLimits, SequencedTerminalEvent, ShardPool, SpawnSpec, StateChangeEvent, TerminalCmd,
    TerminalHandle,
};

/// Capabilities advertised by `hexomuxd` in Wire Protocol v1.
pub const SERVER_CAPABILITIES: Capabilities = Capabilities::ALL_V1;

/// Configuration for running a standalone `hexomuxd` daemon instance.
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub socket_path: PathBuf,
    pub manifest_path: Option<PathBuf>,
    pub max_frame_payload_len: u32,
    pub default_fps: u16,
    pub num_shards: usize,
    pub scrollback_limits: ScrollbackLimits,
}

impl DaemonConfig {
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        let default_shards = std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 8))
            .unwrap_or(4);
        Self {
            socket_path: socket_path.into(),
            manifest_path: None,
            max_frame_payload_len: DEFAULT_MAX_FRAME_PAYLOAD_LEN,
            default_fps: 60,
            num_shards: default_shards,
            scrollback_limits: ScrollbackLimits::default(),
        }
    }
}

struct DaemonState {
    terminals: RwLock<HashMap<TerminalId, Arc<TerminalHandle>>>,
    manifest: Mutex<Manifest>,
    manifest_path: Option<PathBuf>,
    shards: ShardPool,
    max_frame_payload_len: u32,
    default_fps: u16,
    server_instance_id: u64,
    next_client_id: AtomicU64,
    shutdown: AtomicBool,
    shutdown_notify: Notify,
}

impl DaemonState {
    fn save_manifest_locked(&self, manifest: &Manifest) -> Result<(), (ErrorCode, String)> {
        if let Some(ref path) = self.manifest_path {
            manifest.save_atomic(path).map_err(|err| {
                (
                    ErrorCode::Internal,
                    format!("failed to persist manifest {}: {err}", path.display()),
                )
            })?;
        }
        Ok(())
    }

    fn get_terminal(&self, tid: TerminalId) -> Option<Arc<TerminalHandle>> {
        self.terminals
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&tid)
            .cloned()
    }

    fn list_terminals(&self) -> Vec<TerminalInfo> {
        let guard = self.terminals.read().unwrap_or_else(|e| e.into_inner());
        let mut list: Vec<TerminalInfo> = guard.values().map(|h| h.info()).collect();
        list.sort_by_key(|info| info.terminal_ref.terminal_id);
        list
    }
}

/// Handle to a running embedded daemon (used by tests or programmatic callers).
pub struct DaemonHandle {
    socket_path: PathBuf,
    state: Arc<DaemonState>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl DaemonHandle {
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Gracefully stop the daemon, terminate and reap all children, preserve manifest, and unlink socket.
    pub fn shutdown(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.state.shutdown.store(true, Ordering::SeqCst);
        self.state.shutdown_notify.notify_waiters();
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for DaemonHandle {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

/// Spawn `hexomuxd` on a dedicated background thread and return once the Unix socket is bound and ready.
pub fn spawn_daemon(config: DaemonConfig) -> io::Result<DaemonHandle> {
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<io::Result<Arc<DaemonState>>>();
    let socket_path = config.socket_path.clone();

    let join = std::thread::Builder::new()
        .name("hexomuxd-main".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(err) => {
                    let _ = ready_tx.send(Err(err));
                    return;
                }
            };
            rt.block_on(async move {
                match init_daemon(config).await {
                    Ok((listener, state, sock_path)) => {
                        let state_for_caller = Arc::clone(&state);
                        if ready_tx.send(Ok(state_for_caller)).is_err() {
                            cleanup_daemon(state, &sock_path).await;
                            return;
                        }
                        serve_until_shutdown(listener, state, &sock_path, false).await;
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                    }
                }
            });
        })?;

    match ready_rx.recv() {
        Ok(Ok(state)) => Ok(DaemonHandle {
            socket_path,
            state,
            join: Some(join),
        }),
        Ok(Err(err)) => {
            let _ = join.join();
            Err(err)
        }
        Err(_) => {
            let _ = join.join();
            Err(io::Error::other("daemon thread exited before ready"))
        }
    }
}

/// Run `hexomuxd` in the foreground until `SIGINT` or `SIGTERM` is received.
pub async fn run_daemon_foreground(config: DaemonConfig) -> io::Result<()> {
    let (listener, state, sock_path) = init_daemon(config).await?;
    serve_until_shutdown(listener, state, &sock_path, true).await;
    Ok(())
}

async fn init_daemon(
    config: DaemonConfig,
) -> io::Result<(UnixListener, Arc<DaemonState>, PathBuf)> {
    let manifest = match config.manifest_path {
        Some(ref path) => Manifest::load(path)?,
        None => Manifest::default(),
    };

    let shards = ShardPool::with_scrollback_limits(config.num_shards, config.scrollback_limits)?;

    let std_listener = bind_unix_listener(&config.socket_path)
        .map_err(|err| io::Error::other(format!("failed to bind Unix socket: {err}")))?;
    std_listener.set_nonblocking(true)?;
    let listener = UnixListener::from_std(std_listener)?;

    let now_ms = unix_time_ms();
    let pid = u64::from(std::process::id());
    let server_instance_id = now_ms ^ (pid.wrapping_mul(0x9E37_79B9_7F4A_7C15));

    // Reload saved manifest descriptors as exited/restorable without launching any commands!
    let mut initial_terminals = HashMap::with_capacity(manifest.terminals.len());
    for desc in &manifest.terminals {
        let handle = shards
            .load_restorable(desc.clone())
            .await
            .map_err(|(_, msg)| {
                io::Error::other(format!(
                    "failed to reload terminal {}: {msg}",
                    desc.terminal_id
                ))
            })?;
        initial_terminals.insert(desc.id(), handle);
    }

    let state = Arc::new(DaemonState {
        terminals: RwLock::new(initial_terminals),
        manifest: Mutex::new(manifest),
        manifest_path: config.manifest_path,
        shards,
        max_frame_payload_len: config
            .max_frame_payload_len
            .clamp(MIN_FRAME_PAYLOAD_LEN, MAX_FRAME_PAYLOAD_LEN),
        default_fps: config.default_fps.max(1),
        server_instance_id,
        next_client_id: AtomicU64::new(1),
        shutdown: AtomicBool::new(false),
        shutdown_notify: Notify::new(),
    });

    Ok((listener, state, config.socket_path))
}

async fn serve_until_shutdown(
    listener: UnixListener,
    state: Arc<DaemonState>,
    sock_path: &Path,
    install_signals: bool,
) {
    let mut client_tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();

    if install_signals {
        let sig_state = Arc::clone(&state);
        tokio::spawn(async move {
            wait_for_shutdown_signal().await;
            sig_state.shutdown.store(true, Ordering::SeqCst);
            sig_state.shutdown_notify.notify_waiters();
        });
    }

    loop {
        if state.shutdown.load(Ordering::SeqCst) {
            break;
        }
        tokio::select! {
            _ = state.shutdown_notify.notified() => {
                if state.shutdown.load(Ordering::SeqCst) {
                    break;
                }
            }
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, _addr)) => {
                        if !verify_same_user(&stream) {
                            drop(stream);
                            continue;
                        }
                        let c_state = Arc::clone(&state);
                        client_tasks.push(tokio::spawn(async move {
                            handle_client(stream, c_state).await;
                        }));
                        client_tasks.retain(|h| !h.is_finished());
                    }
                    Err(_) => {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }
            }
        }
    }

    drop(listener);
    for task in client_tasks {
        task.abort();
    }
    cleanup_daemon(state, sock_path).await;
}

async fn cleanup_daemon(state: Arc<DaemonState>, sock_path: &Path) {
    // Gracefully terminate and reap all running child processes while leaving manifest intact on disk.
    let handles: Vec<Arc<TerminalHandle>> = {
        let guard = state.terminals.read().unwrap_or_else(|e| e.into_inner());
        guard.values().cloned().collect()
    };
    for handle in handles {
        let (tx, rx) = oneshot::channel();
        if handle
            .send_cmd(TerminalCmd::Close {
                expected_inc: None,
                force: false,
                reply: tx,
            })
            .await
            .is_ok()
        {
            let _ = tokio::time::timeout(Duration::from_secs(3), rx).await;
        }
    }
    let _ = std::fs::remove_file(sock_path);
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        let mut sigint =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok();
        tokio::select! {
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
            _ = async {
                if let Some(ref mut s) = sigint {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
}

fn verify_same_user(stream: &UnixStream) -> bool {
    let my_uid = rustix::process::geteuid().as_raw();
    match stream.peer_cred() {
        Ok(cred) => cred.uid() == my_uid,
        Err(_) => false,
    }
}

async fn read_frame_async(
    reader: &mut OwnedReadHalf,
    max_frame_payload: u32,
) -> Result<Frame, ProtocolError> {
    let mut hdr_bytes = [0u8; FRAME_HEADER_LEN];
    reader.read_exact(&mut hdr_bytes).await?;
    let header = FrameHeader::decode(&hdr_bytes, max_frame_payload)?;
    let mut payload = vec![0u8; header.payload_len as usize];
    if !payload.is_empty() {
        reader.read_exact(&mut payload).await?;
    }
    Ok(Frame { header, payload })
}

async fn write_frame_async(
    writer: &mut OwnedWriteHalf,
    frame: &Frame,
    max_frame_payload: u32,
) -> Result<(), ProtocolError> {
    let effective_max = max_frame_payload.min(MAX_FRAME_PAYLOAD_LEN);
    if frame.header.payload_len > effective_max {
        return Err(ProtocolError::FrameTooLarge {
            len: frame.header.payload_len,
            max: effective_max,
        });
    }
    let hdr = frame.header.encode();
    writer.write_all(&hdr).await?;
    if !frame.payload.is_empty() {
        writer.write_all(&frame.payload).await?;
    }
    Ok(())
}

async fn send_message_direct(
    writer: &mut OwnedWriteHalf,
    request_id: u32,
    msg: &Message,
    max_frame_payload: u32,
    stream_id_gen: &AtomicU32,
) -> Result<(), ProtocolError> {
    let stream_id = stream_id_gen.fetch_add(1, Ordering::Relaxed).max(1);
    let frames = msg.to_frames(request_id, max_frame_payload, stream_id)?;
    for frame in &frames {
        write_frame_async(writer, frame, max_frame_payload).await?;
    }
    writer.flush().await?;
    Ok(())
}

async fn send_handshake_error(
    writer: &mut OwnedWriteHalf,
    request_id: u32,
    code: ErrorCode,
    message: String,
) {
    let msg = Message::Error {
        code,
        terminal_ref: None,
        message,
    };
    let dummy = AtomicU32::new(1);
    let _ = send_message_direct(
        writer,
        request_id,
        &msg,
        DEFAULT_MAX_FRAME_PAYLOAD_LEN,
        &dummy,
    )
    .await;
}

struct ClientSub {
    handle: Arc<TerminalHandle>,
    incarnation: Incarnation,
    priority: SubscriptionPriority,
    explicit_read_only: bool,
    max_fps: u16,
    last_sent_seq: u64,
    last_sent_at: Instant,
    force_snapshot: bool,
    last_grid_gen: u64,
    event_task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for ClientSub {
    fn drop(&mut self) {
        if let Some(task) = self.event_task.take() {
            task.abort();
        }
    }
}

/// Apply clean capability-downgrade masking to outbound grid frames so clients that did not
/// negotiate `CAP_EVENTS_HYPERLINKS`, `CAP_KITTY_KEYBOARD`, or `CAP_SYNCHRONIZED_OUTPUT` never
/// observe unnegotiated cell hyperlink IDs or capability-gated mode flags.
fn downgrade_grid_message(msg: &mut Message, negotiated_caps: Capabilities) {
    let allow_links = negotiated_caps.contains(Capabilities::EVENTS_HYPERLINKS);
    let allow_kitty = negotiated_caps.contains(Capabilities::KITTY_KEYBOARD);
    let allow_sync = negotiated_caps.contains(Capabilities::SYNCHRONIZED_OUTPUT);
    if allow_links && allow_kitty && allow_sync {
        return;
    }
    match msg {
        Message::GridSnapshot {
            modes, rows_data, ..
        } => {
            if !allow_kitty {
                modes.0 &= !TerminalModes::KITTY_KEYBOARD_ACTIVE;
            }
            if !allow_sync {
                modes.0 &= !TerminalModes::SYNCHRONIZED_OUTPUT;
            }
            if !allow_links {
                for row in rows_data {
                    for cell in &mut row.cells {
                        cell.style.hyperlink_id = 0;
                    }
                }
            }
        }
        Message::GridUpdate {
            modes, dirty_rows, ..
        } => {
            if !allow_kitty {
                modes.0 &= !TerminalModes::KITTY_KEYBOARD_ACTIVE;
            }
            if !allow_sync {
                modes.0 &= !TerminalModes::SYNCHRONIZED_OUTPUT;
            }
            if !allow_links {
                for dr in dirty_rows {
                    for cell in &mut dr.row.cells {
                        cell.style.hyperlink_id = 0;
                    }
                }
            }
        }
        _ => {}
    }
}

async fn handle_client(stream: UnixStream, state: Arc<DaemonState>) {
    let (mut reader, mut writer) = stream.into_split();

    // 1. Handshake: expect unfragmented v1 HELLO within 5 seconds
    let first_frame = match tokio::time::timeout(
        Duration::from_secs(5),
        read_frame_async(&mut reader, MAX_FRAME_PAYLOAD_LEN),
    )
    .await
    {
        Ok(Ok(f)) => f,
        Ok(Err(ProtocolError::UnsupportedVersion { found, .. })) => {
            send_handshake_error(
                &mut writer,
                0,
                ErrorCode::UnsupportedVersion,
                format!("unsupported wire protocol version {found}; server supports v{PROTOCOL_VERSION_V1}"),
            )
            .await;
            return;
        }
        Ok(Err(err)) => {
            send_handshake_error(&mut writer, 0, ErrorCode::InvalidFrame, err.to_string()).await;
            return;
        }
        Err(_) => {
            send_handshake_error(
                &mut writer,
                0,
                ErrorCode::InvalidFrame,
                "timed out waiting for HELLO".into(),
            )
            .await;
            return;
        }
    };

    let req_id = first_frame.header.request_id;
    let mut reassembler = FragmentReassembler::new();
    let reassembled = match reassembler.push(first_frame) {
        Ok(Some(r)) => r,
        _ => {
            send_handshake_error(
                &mut writer,
                req_id,
                ErrorCode::InvalidFrame,
                "HELLO must be sent as a single unfragmented frame".into(),
            )
            .await;
            return;
        }
    };

    let (_, first_msg) = match Message::from_reassembled(&reassembled) {
        Ok(m) => m,
        Err(err) => {
            send_handshake_error(
                &mut writer,
                req_id,
                ErrorCode::InvalidFrame,
                err.to_string(),
            )
            .await;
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
                &mut writer,
                req_id,
                ErrorCode::InvalidOpcode,
                "expected HELLO as first message".into(),
            )
            .await;
            return;
        }
    };

    if client_min > client_max
        || PROTOCOL_VERSION_V1 < client_min
        || PROTOCOL_VERSION_V1 > client_max
    {
        send_handshake_error(
            &mut writer,
            req_id,
            ErrorCode::UnsupportedVersion,
            format!(
                "version range {client_min}..={client_max} does not include v{PROTOCOL_VERSION_V1}"
            ),
        )
        .await;
        return;
    }

    let negotiated_caps = client_caps.intersect(SERVER_CAPABILITIES);
    let negotiated_max_frame = client_max_frame
        .min(state.max_frame_payload_len)
        .clamp(MIN_FRAME_PAYLOAD_LEN, MAX_FRAME_PAYLOAD_LEN);

    let welcome = Message::Welcome {
        negotiated_version: PROTOCOL_VERSION_V1,
        server_capabilities: SERVER_CAPABILITIES,
        negotiated_capabilities: negotiated_caps,
        max_frame_payload_len: negotiated_max_frame,
        max_paste_len: MAX_PASTE_LEN as u32,
        server_name: "hexomuxd".into(),
        server_instance_id: state.server_instance_id,
    };

    let stream_id_gen = Arc::new(AtomicU32::new(1));
    if send_message_direct(
        &mut writer,
        req_id,
        &welcome,
        negotiated_max_frame,
        &stream_id_gen,
    )
    .await
    .is_err()
    {
        return;
    }

    // 2. Active session: separate high-priority control writer & subscription grid streamer
    let client_id = state.next_client_id.fetch_add(1, Ordering::Relaxed);
    let (ctrl_tx, ctrl_rx) = mpsc::channel::<(u32, Message)>(256);
    let subs: Arc<Mutex<HashMap<TerminalId, ClientSub>>> = Arc::new(Mutex::new(HashMap::new()));
    let wake_writer = Arc::new(Notify::new());
    let client_closed = Arc::new(AtomicBool::new(false));

    // Forward global TerminalStateChanged broadcasts to this client's control queue
    let mut state_ev_rx = state.shards.subscribe_state_events();
    let ev_ctrl_tx = ctrl_tx.clone();
    let ev_closed = Arc::clone(&client_closed);
    let ev_task = tokio::spawn(async move {
        loop {
            match state_ev_rx.recv().await {
                Ok(StateChangeEvent {
                    terminal_ref,
                    state: new_state,
                }) => {
                    if ev_closed.load(Ordering::Relaxed) {
                        break;
                    }
                    let _ = ev_ctrl_tx.try_send((
                        0,
                        Message::TerminalStateChanged {
                            terminal_ref,
                            state: new_state,
                        },
                    ));
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    // Spawn outbound writer task
    let w_subs = Arc::clone(&subs);
    let w_wake = Arc::clone(&wake_writer);
    let w_closed = Arc::clone(&client_closed);
    let w_state = Arc::clone(&state);
    let w_stream_id = Arc::clone(&stream_id_gen);
    let writer_task = tokio::spawn(async move {
        writer_loop(
            writer,
            ctrl_rx,
            w_subs,
            w_wake,
            w_state,
            negotiated_caps,
            negotiated_max_frame,
            w_stream_id,
            w_closed,
        )
        .await;
    });

    // Inbound reader loop
    let mut in_reassembler = FragmentReassembler::new();
    while !state.shutdown.load(Ordering::Relaxed) && !client_closed.load(Ordering::Relaxed) {
        let frame = match read_frame_async(&mut reader, negotiated_max_frame).await {
            Ok(f) => f,
            Err(ProtocolError::Io(_)) => {
                // Client disconnected cleanly or abruptly; leave all running terminals alive!
                break;
            }
            Err(err) => {
                let _ = ctrl_tx
                    .send((
                        0,
                        Message::Error {
                            code: ErrorCode::InvalidFrame,
                            terminal_ref: None,
                            message: err.to_string(),
                        },
                    ))
                    .await;
                break;
            }
        };

        if frame.header.flags.is_fragmented()
            && !negotiated_caps.contains(Capabilities::FRAGMENTATION)
        {
            send_err(
                &ctrl_tx,
                frame.header.request_id,
                ErrorCode::CapabilityNotNegotiated,
                None,
                "fragmented wire frames require CAP_FRAGMENTATION, which was not negotiated".into(),
            )
            .await;
            continue;
        }

        let reassembled = match in_reassembler.push(frame) {
            Ok(Some(r)) => r,
            Ok(None) => continue,
            Err(err) => {
                let _ = ctrl_tx
                    .send((
                        0,
                        Message::Error {
                            code: ErrorCode::InvalidFrame,
                            terminal_ref: None,
                            message: err.to_string(),
                        },
                    ))
                    .await;
                break;
            }
        };

        let (request_id, msg) = match Message::from_reassembled(&reassembled) {
            Ok(pair) => pair,
            Err(err) => {
                let _ = ctrl_tx
                    .send((
                        reassembled.request_id,
                        Message::Error {
                            code: ErrorCode::InvalidFrame,
                            terminal_ref: None,
                            message: err.to_string(),
                        },
                    ))
                    .await;
                break;
            }
        };

        handle_request(
            client_id,
            request_id,
            msg,
            negotiated_caps,
            &state,
            &subs,
            &wake_writer,
            &ctrl_tx,
            &client_closed,
        )
        .await;
    }

    // Release interactive ownership & observer registrations on disconnect (clean or abrupt)
    let subscribed_handles: Vec<Arc<TerminalHandle>> = {
        let mut guard = subs.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .drain()
            .map(|(_, sub)| Arc::clone(&sub.handle))
            .collect()
    };
    for handle in subscribed_handles {
        let _ = handle
            .send_cmd(TerminalCmd::UnregisterSubscriber { client_id })
            .await;
    }

    ev_task.abort();
    drop(ctrl_tx);
    client_closed.store(true, Ordering::SeqCst);
    wake_writer.notify_one();
    let _ = writer_task.await;
}

#[allow(clippy::too_many_arguments)]
async fn writer_loop(
    mut writer: OwnedWriteHalf,
    mut ctrl_rx: mpsc::Receiver<(u32, Message)>,
    subs: Arc<Mutex<HashMap<TerminalId, ClientSub>>>,
    wake_writer: Arc<Notify>,
    state: Arc<DaemonState>,
    negotiated_caps: Capabilities,
    max_frame_payload: u32,
    stream_id_gen: Arc<AtomicU32>,
    client_closed: Arc<AtomicBool>,
) {
    let allow_fragmentation = negotiated_caps.contains(Capabilities::FRAGMENTATION);
    let grid_wake = state.shards.grid_wake();

    while !state.shutdown.load(Ordering::Relaxed) && !client_closed.load(Ordering::Relaxed) {
        // 1. Always drain high-priority control replies first
        while let Ok((req_id, msg)) = ctrl_rx.try_recv() {
            if send_message_interleaved(
                &mut writer,
                req_id,
                &msg,
                &mut ctrl_rx,
                max_frame_payload,
                allow_fragmentation,
                &stream_id_gen,
            )
            .await
            .is_err()
            {
                client_closed.store(true, Ordering::SeqCst);
                return;
            }
        }

        // 2. Collect due subscribed grid frames ordered by priority (High -> Normal -> Low)
        let now = Instant::now();
        let mut due_frames: Vec<(
            SubscriptionPriority,
            TerminalId,
            u64,
            Incarnation,
            u64,
            Message,
        )> = Vec::new();
        let mut next_wake = Duration::from_millis(8);

        {
            let subs_guard = subs.lock().unwrap_or_else(|e| e.into_inner());
            for (&tid, sub) in subs_guard.iter() {
                if sub.priority == SubscriptionPriority::Paused {
                    continue;
                }
                let eff_fps = if sub.max_fps == 0 {
                    state.default_fps
                } else {
                    sub.max_fps
                }
                .max(1);
                let min_interval = Duration::from_millis((1000 / u64::from(eff_fps)).max(1));

                let cur_ref = sub.handle.current_ref();
                let inc_changed = cur_ref.incarnation != sub.incarnation;
                let force_snap = sub.force_snapshot || inc_changed;

                let grid = sub.handle.grid_snapshot();
                let base_seq = if force_snap { 0 } else { sub.last_sent_seq };
                if !force_snap && grid.frame_seq == sub.last_sent_seq {
                    continue;
                }

                // Mandatory atomic snapshots (resize, alt-screen switch, respawn) bypass FPS pacing
                // so updated dimensions propagate immediately to all viewers.
                let urgent_snap = force_snap || base_seq == 0 || base_seq < grid.snapshot_seq;
                let elapsed = now.duration_since(sub.last_sent_at);
                if !urgent_snap && elapsed < min_interval {
                    let wait = min_interval - elapsed;
                    if wait < next_wake {
                        next_wake = wait;
                    }
                    continue;
                }

                if let Some((seq, mut msg)) =
                    grid.frame_for_subscriber(cur_ref, base_seq, force_snap)
                {
                    downgrade_grid_message(&mut msg, negotiated_caps);
                    let gen = *sub.handle.subscribe_grid().borrow();
                    due_frames.push((sub.priority, tid, seq, cur_ref.incarnation, gen, msg));
                }
            }
        }

        if !due_frames.is_empty() {
            due_frames.sort_by_key(|(prio, tid, _, _, _, _)| (*prio, *tid));
            for (_prio, tid, seq, inc, gen, msg) in due_frames {
                if send_message_interleaved(
                    &mut writer,
                    0,
                    &msg,
                    &mut ctrl_rx,
                    max_frame_payload,
                    allow_fragmentation,
                    &stream_id_gen,
                )
                .await
                .is_err()
                {
                    client_closed.store(true, Ordering::SeqCst);
                    return;
                }

                let mut subs_guard = subs.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(sub) = subs_guard.get_mut(&tid) {
                    sub.incarnation = inc;
                    sub.last_sent_seq = seq;
                    sub.last_sent_at = Instant::now();
                    sub.force_snapshot = false;
                    sub.last_grid_gen = gen;
                }
            }
            continue;
        }

        // 3. Sleep briefly or wake immediately on control message / grid update / subscription notify
        tokio::select! {
            maybe_ctrl = ctrl_rx.recv() => {
                match maybe_ctrl {
                    Some((req_id, msg)) => {
                        if send_message_interleaved(
                            &mut writer,
                            req_id,
                            &msg,
                            &mut ctrl_rx,
                            max_frame_payload,
                            allow_fragmentation,
                            &stream_id_gen,
                        )
                        .await
                        .is_err()
                        {
                            client_closed.store(true, Ordering::SeqCst);
                            return;
                        }
                    }
                    None => {
                        client_closed.store(true, Ordering::SeqCst);
                        return;
                    }
                }
            }
            _ = wake_writer.notified() => {}
            _ = grid_wake.notified() => {}
            _ = tokio::time::sleep(next_wake) => {}
        }
    }

    // Drain any final queued control/error frames (e.g. InvalidFrame before closing the connection)
    while let Ok((req_id, msg)) = ctrl_rx.try_recv() {
        if send_message_interleaved(
            &mut writer,
            req_id,
            &msg,
            &mut ctrl_rx,
            max_frame_payload,
            allow_fragmentation,
            &stream_id_gen,
        )
        .await
        .is_err()
        {
            break;
        }
    }
}

/// Write a logical message to the socket, fragmenting if it exceeds `max_frame_payload` and
/// interleaving any pending high-priority control frames between fragments.
async fn send_message_interleaved(
    writer: &mut OwnedWriteHalf,
    request_id: u32,
    msg: &Message,
    ctrl_rx: &mut mpsc::Receiver<(u32, Message)>,
    max_frame_payload: u32,
    allow_fragmentation: bool,
    stream_id_gen: &AtomicU32,
) -> Result<(), ProtocolError> {
    let stream_id = stream_id_gen.fetch_add(1, Ordering::Relaxed).max(1);
    let frames = msg.to_frames(request_id, max_frame_payload, stream_id)?;
    if frames.len() > 1 && !allow_fragmentation {
        let err = Message::Error {
            code: ErrorCode::LimitExceeded,
            terminal_ref: None,
            message: format!(
                "message {:?} requires fragmentation ({} frames) but CAP_FRAGMENTATION was not negotiated",
                msg.opcode(),
                frames.len()
            ),
        };
        let err_frames = err.to_frames(request_id, max_frame_payload, stream_id + 1)?;
        for f in &err_frames {
            write_frame_async(writer, f, max_frame_payload).await?;
        }
        writer.flush().await?;
        return Ok(());
    }

    for (idx, frame) in frames.iter().enumerate() {
        write_frame_async(writer, frame, max_frame_payload).await?;
        // Interleave any queued control replies between fragments to prevent head-of-line blocking!
        if idx + 1 < frames.len() {
            while let Ok((c_req_id, c_msg)) = ctrl_rx.try_recv() {
                let c_stream_id = stream_id_gen.fetch_add(1, Ordering::Relaxed).max(1);
                let c_frames = c_msg.to_frames(c_req_id, max_frame_payload, c_stream_id)?;
                for cf in &c_frames {
                    write_frame_async(writer, cf, max_frame_payload).await?;
                }
            }
        }
    }
    writer.flush().await?;
    Ok(())
}

async fn send_err(
    ctrl_tx: &mpsc::Sender<(u32, Message)>,
    request_id: u32,
    code: ErrorCode,
    terminal_ref: Option<TerminalRef>,
    message: String,
) {
    let _ = ctrl_tx
        .send((
            request_id,
            Message::Error {
                code,
                terminal_ref,
                message,
            },
        ))
        .await;
}

#[allow(clippy::too_many_arguments)]
async fn handle_request(
    client_id: u64,
    request_id: u32,
    msg: Message,
    negotiated_caps: Capabilities,
    state: &Arc<DaemonState>,
    subs: &Arc<Mutex<HashMap<TerminalId, ClientSub>>>,
    wake_writer: &Arc<Notify>,
    ctrl_tx: &mpsc::Sender<(u32, Message)>,
    client_closed: &Arc<AtomicBool>,
) {
    // Enforce capability gating strictly per Protocol v1 Section 6
    let req_cap = msg.required_capability();
    if !req_cap.is_empty() && !negotiated_caps.contains(req_cap) {
        send_err(
            ctrl_tx,
            request_id,
            ErrorCode::CapabilityNotNegotiated,
            None,
            format!(
                "opcode {:?} requires capability mask 0x{:x}, which was not negotiated",
                msg.opcode(),
                req_cap.0
            ),
        )
        .await;
        return;
    }

    match msg {
        Message::Ping {
            nonce,
            timestamp_us,
        } => {
            let _ = ctrl_tx
                .send((
                    request_id,
                    Message::Pong {
                        nonce,
                        timestamp_us,
                    },
                ))
                .await;
        }

        Message::TerminalList => {
            let terminals = state.list_terminals();
            let _ = ctrl_tx
                .send((request_id, Message::TerminalListResponse { terminals }))
                .await;
        }

        Message::TerminalCreate {
            cols,
            rows,
            argv,
            cwd,
            env,
        } => {
            if let Err(err) = validate_grid_dims(cols, rows) {
                send_err(
                    ctrl_tx,
                    request_id,
                    ErrorCode::InvalidArgument,
                    None,
                    err.to_string(),
                )
                .await;
                return;
            }

            let resolved_cwd = match cwd {
                Some(dir) if !dir.is_empty() => dir,
                _ => std::env::current_dir()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| "/".to_string()),
            };
            let resolved_argv = if argv.is_empty() {
                let shell = std::env::var("SHELL")
                    .ok()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "/bin/sh".to_string());
                vec![shell]
            } else {
                argv
            };

            let (clean_env, labels) = split_labels_from_env(env);
            let created_at_ms = unix_time_ms();
            let tid_raw = {
                let mut m = state.manifest.lock().unwrap_or_else(|e| e.into_inner());
                m.alloc_terminal_id()
            };
            let tid = TerminalId(tid_raw);
            let inc = Incarnation(1);

            let spec = SpawnSpec {
                argv: resolved_argv.clone(),
                cwd: resolved_cwd.clone(),
                env: clean_env.clone(),
                labels: labels.clone(),
                cols,
                rows,
            };

            match state.shards.spawn_live(tid, inc, created_at_ms, spec).await {
                Ok(handle) => {
                    let info = handle.info();
                    let desc = TerminalDescriptor {
                        terminal_id: tid_raw,
                        incarnation: inc.0,
                        cwd: resolved_cwd,
                        argv: resolved_argv,
                        env: clean_env,
                        cols,
                        rows,
                        labels,
                        created_at_ms,
                    };

                    let save_res = {
                        let mut m = state.manifest.lock().unwrap_or_else(|e| e.into_inner());
                        m.upsert(desc);
                        state.save_manifest_locked(&m)
                    };
                    if let Err((code, detail)) = save_res {
                        let (c_tx, c_rx) = oneshot::channel();
                        let _ = handle
                            .send_cmd(TerminalCmd::Close {
                                expected_inc: None,
                                force: true,
                                reply: c_tx,
                            })
                            .await;
                        let _ = c_rx.await;
                        send_err(ctrl_tx, request_id, code, None, detail).await;
                        return;
                    }

                    state
                        .terminals
                        .write()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(tid, handle);

                    let _ = ctrl_tx
                        .send((request_id, Message::TerminalCreateResponse { info }))
                        .await;
                }
                Err((code, detail)) => {
                    send_err(ctrl_tx, request_id, code, None, detail).await;
                }
            }
        }

        Message::TerminalClose {
            terminal_ref,
            force,
        } => {
            let Some(handle) = state.get_terminal(terminal_ref.terminal_id) else {
                send_err(
                    ctrl_tx,
                    request_id,
                    ErrorCode::TerminalNotFound,
                    Some(terminal_ref),
                    format!("terminal {} not found", terminal_ref.terminal_id.0),
                )
                .await;
                return;
            };

            let (tx, rx) = oneshot::channel();
            if let Err((code, detail)) = handle
                .send_cmd(TerminalCmd::Close {
                    expected_inc: Some(terminal_ref.incarnation),
                    force,
                    reply: tx,
                })
                .await
            {
                send_err(ctrl_tx, request_id, code, Some(terminal_ref), detail).await;
                return;
            }

            match rx.await {
                Ok(Ok(())) => {
                    state
                        .terminals
                        .write()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&terminal_ref.terminal_id);
                    subs.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&terminal_ref.terminal_id);
                    {
                        let mut m = state.manifest.lock().unwrap_or_else(|e| e.into_inner());
                        m.remove(terminal_ref.terminal_id.0);
                        let _ = state.save_manifest_locked(&m);
                    }
                    let _ = ctrl_tx.send((request_id, Message::Ok)).await;
                }
                Ok(Err((code, detail))) => {
                    send_err(ctrl_tx, request_id, code, Some(terminal_ref), detail).await;
                }
                Err(_) => {
                    send_err(
                        ctrl_tx,
                        request_id,
                        ErrorCode::Internal,
                        Some(terminal_ref),
                        "terminal actor closed unexpectedly".into(),
                    )
                    .await;
                }
            }
        }

        Message::TerminalRespawn {
            terminal_ref,
            argv,
            cwd,
            env,
        } => {
            let Some(handle) = state.get_terminal(terminal_ref.terminal_id) else {
                send_err(
                    ctrl_tx,
                    request_id,
                    ErrorCode::TerminalNotFound,
                    Some(terminal_ref),
                    format!("terminal {} not found", terminal_ref.terminal_id.0),
                )
                .await;
                return;
            };

            let saved = {
                let m = state.manifest.lock().unwrap_or_else(|e| e.into_inner());
                m.get(terminal_ref.terminal_id.0).cloned()
            };

            let cur_info = handle.info();
            let (clean_env, new_labels) = split_labels_from_env(env);

            let resolved_argv = if !argv.is_empty() {
                argv
            } else if let Some(ref d) = saved {
                d.argv.clone()
            } else {
                vec![std::env::var("SHELL")
                    .ok()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "/bin/sh".to_string())]
            };

            let resolved_cwd = match cwd {
                Some(dir) if !dir.is_empty() => dir,
                _ => saved.as_ref().map(|d| d.cwd.clone()).unwrap_or_else(|| {
                    std::env::current_dir()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_else(|_| "/".to_string())
                }),
            };

            let resolved_env = if !clean_env.is_empty() {
                clean_env
            } else {
                saved.as_ref().map(|d| d.env.clone()).unwrap_or_default()
            };

            let mut resolved_labels = saved.as_ref().map(|d| d.labels.clone()).unwrap_or_default();
            for (k, v) in new_labels {
                resolved_labels.insert(k, v);
            }

            let spec = SpawnSpec {
                argv: resolved_argv.clone(),
                cwd: resolved_cwd.clone(),
                env: resolved_env.clone(),
                labels: resolved_labels.clone(),
                cols: cur_info.cols,
                rows: cur_info.rows,
            };

            let (tx, rx) = oneshot::channel();
            if let Err((code, detail)) = handle
                .send_cmd(TerminalCmd::Respawn {
                    expected_inc: terminal_ref.incarnation,
                    spec,
                    reply: tx,
                })
                .await
            {
                send_err(ctrl_tx, request_id, code, Some(terminal_ref), detail).await;
                return;
            }

            match rx.await {
                Ok(Ok(info)) => {
                    {
                        let mut m = state.manifest.lock().unwrap_or_else(|e| e.into_inner());
                        let desc = TerminalDescriptor {
                            terminal_id: info.terminal_ref.terminal_id.0,
                            incarnation: info.terminal_ref.incarnation.0,
                            cwd: resolved_cwd,
                            argv: resolved_argv,
                            env: resolved_env,
                            cols: info.cols,
                            rows: info.rows,
                            labels: resolved_labels,
                            created_at_ms: info.created_at_ms,
                        };
                        m.upsert(desc);
                        let _ = state.save_manifest_locked(&m);
                    }

                    {
                        let mut s_guard = subs.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(sub) = s_guard.get_mut(&terminal_ref.terminal_id) {
                            sub.incarnation = info.terminal_ref.incarnation;
                            sub.last_sent_seq = 0;
                            sub.force_snapshot = true;
                        }
                    }
                    wake_writer.notify_one();

                    let _ = ctrl_tx
                        .send((request_id, Message::TerminalRespawnResponse { info }))
                        .await;
                }
                Ok(Err((code, detail))) => {
                    send_err(ctrl_tx, request_id, code, Some(terminal_ref), detail).await;
                }
                Err(_) => {
                    send_err(
                        ctrl_tx,
                        request_id,
                        ErrorCode::Internal,
                        Some(terminal_ref),
                        "terminal actor dropped respawn reply".into(),
                    )
                    .await;
                }
            }
        }

        Message::TerminalSignal {
            terminal_ref,
            signal,
        } => {
            let Some(handle) = state.get_terminal(terminal_ref.terminal_id) else {
                send_err(
                    ctrl_tx,
                    request_id,
                    ErrorCode::TerminalNotFound,
                    Some(terminal_ref),
                    format!("terminal {} not found", terminal_ref.terminal_id.0),
                )
                .await;
                return;
            };

            let (tx, rx) = oneshot::channel();
            if let Err((code, detail)) = handle
                .send_cmd(TerminalCmd::Signal {
                    expected_inc: terminal_ref.incarnation,
                    signal,
                    reply: tx,
                })
                .await
            {
                send_err(ctrl_tx, request_id, code, Some(terminal_ref), detail).await;
                return;
            }
            match rx.await {
                Ok(Ok(())) => {
                    let _ = ctrl_tx.send((request_id, Message::Ok)).await;
                }
                Ok(Err((code, detail))) => {
                    send_err(ctrl_tx, request_id, code, Some(terminal_ref), detail).await;
                }
                Err(_) => {
                    send_err(
                        ctrl_tx,
                        request_id,
                        ErrorCode::Internal,
                        Some(terminal_ref),
                        "terminal actor dropped signal reply".into(),
                    )
                    .await;
                }
            }
        }

        Message::TerminalWait {
            terminal_ref,
            timeout_ms,
        } => {
            let Some(handle) = state.get_terminal(terminal_ref.terminal_id) else {
                send_err(
                    ctrl_tx,
                    request_id,
                    ErrorCode::TerminalNotFound,
                    Some(terminal_ref),
                    format!("terminal {} not found", terminal_ref.terminal_id.0),
                )
                .await;
                return;
            };

            let (cur_inc, cur_state) = handle.current_state();
            if cur_inc != terminal_ref.incarnation {
                send_err(
                    ctrl_tx,
                    request_id,
                    ErrorCode::IncarnationMismatch,
                    Some(terminal_ref),
                    format!(
                        "incarnation mismatch: expected {}, got {}",
                        cur_inc.0, terminal_ref.incarnation.0
                    ),
                )
                .await;
                return;
            }

            if let TerminalState::Exited { exit_code, signal } = cur_state {
                let _ = ctrl_tx
                    .send((
                        request_id,
                        Message::TerminalWaitResponse {
                            terminal_ref,
                            status: WaitStatus::Exited { exit_code, signal },
                        },
                    ))
                    .await;
                return;
            }

            if timeout_ms == 0 {
                let _ = ctrl_tx
                    .send((
                        request_id,
                        Message::TerminalWaitResponse {
                            terminal_ref,
                            status: WaitStatus::Running,
                        },
                    ))
                    .await;
                return;
            }

            // Spawn async waiter so client connection remains unblocked for PING / SIGNAL / INPUT!
            let mut rx = handle.subscribe_state();
            let reply_tx = ctrl_tx.clone();
            tokio::spawn(async move {
                let wait_fut = async move {
                    loop {
                        let (inc, st) = *rx.borrow_and_update();
                        if inc != terminal_ref.incarnation {
                            return Message::Error {
                                code: ErrorCode::IncarnationMismatch,
                                terminal_ref: Some(terminal_ref),
                                message: format!(
                                    "terminal {} respawned to incarnation {} during wait",
                                    terminal_ref.terminal_id.0, inc.0
                                ),
                            };
                        }
                        if let TerminalState::Exited { exit_code, signal } = st {
                            return Message::TerminalWaitResponse {
                                terminal_ref,
                                status: WaitStatus::Exited { exit_code, signal },
                            };
                        }
                        if rx.changed().await.is_err() {
                            return Message::TerminalWaitResponse {
                                terminal_ref,
                                status: WaitStatus::Exited {
                                    exit_code: None,
                                    signal: None,
                                },
                            };
                        }
                    }
                };

                let response = if timeout_ms == u32::MAX {
                    wait_fut.await
                } else {
                    match tokio::time::timeout(
                        Duration::from_millis(u64::from(timeout_ms)),
                        wait_fut,
                    )
                    .await
                    {
                        Ok(msg) => msg,
                        Err(_) => Message::TerminalWaitResponse {
                            terminal_ref,
                            status: WaitStatus::TimedOut,
                        },
                    }
                };
                let _ = reply_tx.send((request_id, response)).await;
            });
        }

        Message::Subscribe {
            terminal_id,
            incarnation,
            priority,
            max_fps,
            flags,
        } => {
            if let Err(err) = flags.validate() {
                send_err(
                    ctrl_tx,
                    request_id,
                    ErrorCode::InvalidArgument,
                    None,
                    err.to_string(),
                )
                .await;
                return;
            }
            let Some(handle) = state.get_terminal(terminal_id) else {
                send_err(
                    ctrl_tx,
                    request_id,
                    ErrorCode::TerminalNotFound,
                    None,
                    format!("terminal {} not found", terminal_id.0),
                )
                .await;
                return;
            };
            let tref = handle.current_ref();
            if let Some(req_inc) = incarnation {
                if req_inc != tref.incarnation {
                    send_err(
                        ctrl_tx,
                        request_id,
                        ErrorCode::IncarnationMismatch,
                        Some(tref),
                        format!(
                            "incarnation mismatch: current is {}, requested {}",
                            tref.incarnation.0, req_inc.0
                        ),
                    )
                    .await;
                    return;
                }
            }

            let explicit_read_only = flags.is_read_only();
            let request_interactive = priority == SubscriptionPriority::High && !explicit_read_only;
            let (own_tx, own_rx) = oneshot::channel();
            if let Err((code, detail)) = handle
                .send_cmd(TerminalCmd::RegisterSubscriber {
                    client_id,
                    request_interactive,
                    reply: own_tx,
                })
                .await
            {
                send_err(ctrl_tx, request_id, code, Some(tref), detail).await;
                return;
            }
            let granted_owner = own_rx.await.unwrap_or(false);
            let effective_priority = if request_interactive && !granted_owner {
                SubscriptionPriority::Normal
            } else {
                priority
            };

            let effective_fps = if max_fps == 0 {
                state.default_fps
            } else {
                max_fps
            };
            let grid = handle.grid_snapshot();
            let initial_snap = if flags.requests_snapshot() {
                let mut snap = grid.snapshot_message(tref);
                downgrade_grid_message(&mut snap, negotiated_caps);
                Some((grid.frame_seq, snap))
            } else {
                None
            };
            let gen = *handle.subscribe_grid().borrow();

            // Subscribe to the separate ordered one-shot event channel BEFORE sending
            // SubscribeResponse so no post-subscribe events are missed and zero historical
            // one-shot side effects are replayed.
            let event_task = if flags.includes_events() {
                let mut ev_rx = handle.subscribe_events();
                let ev_tx = ctrl_tx.clone();
                let ev_closed = Arc::clone(client_closed);
                Some(tokio::spawn(async move {
                    loop {
                        match ev_rx.recv().await {
                            Ok(SequencedTerminalEvent {
                                terminal_ref,
                                event_seq,
                                event,
                            }) => {
                                if ev_closed.load(Ordering::Relaxed) {
                                    break;
                                }
                                let req_cap = event.required_capability();
                                if !req_cap.is_empty() && !negotiated_caps.contains(req_cap) {
                                    continue;
                                }
                                if ev_tx
                                    .send((
                                        0,
                                        Message::TerminalEvent {
                                            terminal_ref,
                                            event_seq,
                                            event,
                                        },
                                    ))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }))
            } else {
                None
            };

            {
                let mut s_guard = subs.lock().unwrap_or_else(|e| e.into_inner());
                s_guard.insert(
                    terminal_id,
                    ClientSub {
                        handle: Arc::clone(&handle),
                        incarnation: tref.incarnation,
                        priority: effective_priority,
                        explicit_read_only,
                        max_fps: effective_fps,
                        last_sent_seq: initial_snap.as_ref().map_or(0, |(seq, _)| *seq),
                        last_sent_at: Instant::now(),
                        force_snapshot: initial_snap.is_none(),
                        last_grid_gen: gen,
                        event_task,
                    },
                );
            }

            let _ = ctrl_tx
                .send((
                    request_id,
                    Message::SubscribeResponse {
                        terminal_ref: tref,
                        priority: effective_priority,
                        effective_max_fps: effective_fps,
                    },
                ))
                .await;
            if let Some((_, snap)) = initial_snap {
                let _ = ctrl_tx.send((0, snap)).await;
            }
            wake_writer.notify_one();
            let _ = SubscribeFlags::NONE;
        }

        Message::Unsubscribe { terminal_id } => {
            let removed = subs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&terminal_id);
            if let Some(sub) = removed {
                let _ = sub
                    .handle
                    .send_cmd(TerminalCmd::UnregisterSubscriber { client_id })
                    .await;
            }
            let _ = ctrl_tx.send((request_id, Message::Ok)).await;
        }

        Message::Resync { terminal_ref, .. } => {
            let Some(handle) = state.get_terminal(terminal_ref.terminal_id) else {
                send_err(
                    ctrl_tx,
                    request_id,
                    ErrorCode::TerminalNotFound,
                    Some(terminal_ref),
                    format!("terminal {} not found", terminal_ref.terminal_id.0),
                )
                .await;
                return;
            };
            let cur_ref = handle.current_ref();
            if cur_ref.incarnation != terminal_ref.incarnation {
                send_err(
                    ctrl_tx,
                    request_id,
                    ErrorCode::IncarnationMismatch,
                    Some(cur_ref),
                    format!(
                        "incarnation mismatch: expected {}, got {}",
                        cur_ref.incarnation.0, terminal_ref.incarnation.0
                    ),
                )
                .await;
                return;
            }

            let grid = handle.grid_snapshot();
            let seq = grid.frame_seq;
            let mut snap = grid.snapshot_message(cur_ref);
            downgrade_grid_message(&mut snap, negotiated_caps);

            {
                let mut s_guard = subs.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(sub) = s_guard.get_mut(&terminal_ref.terminal_id) {
                    sub.incarnation = cur_ref.incarnation;
                    sub.last_sent_seq = seq;
                    sub.last_sent_at = Instant::now();
                    sub.force_snapshot = false;
                }
            }

            let _ = ctrl_tx.send((request_id, Message::Ok)).await;
            let _ = ctrl_tx.send((0, snap)).await;
        }

        Message::SetPriority {
            terminal_id,
            priority,
            max_fps,
        } => {
            let sub_info = {
                let s_guard = subs.lock().unwrap_or_else(|e| e.into_inner());
                s_guard
                    .get(&terminal_id)
                    .map(|sub| (Arc::clone(&sub.handle), sub.explicit_read_only))
            };
            let Some((handle, explicit_read_only)) = sub_info else {
                send_err(
                    ctrl_tx,
                    request_id,
                    ErrorCode::TerminalNotFound,
                    None,
                    format!("not subscribed to terminal {}", terminal_id.0),
                )
                .await;
                return;
            };

            let request_interactive = priority == SubscriptionPriority::High && !explicit_read_only;
            let (own_tx, own_rx) = oneshot::channel();
            let _ = handle
                .send_cmd(TerminalCmd::RegisterSubscriber {
                    client_id,
                    request_interactive,
                    reply: own_tx,
                })
                .await;
            let granted_owner = own_rx.await.unwrap_or(false);
            let effective_priority = if request_interactive && !granted_owner {
                SubscriptionPriority::Normal
            } else {
                priority
            };

            {
                let mut s_guard = subs.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(sub) = s_guard.get_mut(&terminal_id) {
                    let was_paused = sub.priority == SubscriptionPriority::Paused;
                    sub.priority = effective_priority;
                    if max_fps > 0 {
                        sub.max_fps = max_fps;
                    }
                    if was_paused && effective_priority != SubscriptionPriority::Paused {
                        sub.force_snapshot = true;
                    }
                }
            }
            wake_writer.notify_one();
            let _ = ctrl_tx.send((request_id, Message::Ok)).await;
        }

        Message::InputRaw {
            terminal_ref,
            bytes,
        } => {
            dispatch_input_cmd(request_id, terminal_ref, state, ctrl_tx, |reply| {
                TerminalCmd::InputRaw {
                    client_id,
                    expected_inc: terminal_ref.incarnation,
                    bytes,
                    reply,
                }
            })
            .await;
        }

        Message::InputText { terminal_ref, text } => {
            dispatch_input_cmd(request_id, terminal_ref, state, ctrl_tx, |reply| {
                TerminalCmd::InputRaw {
                    client_id,
                    expected_inc: terminal_ref.incarnation,
                    bytes: text.into_bytes(),
                    reply,
                }
            })
            .await;
        }

        Message::InputPaste { terminal_ref, data } => {
            dispatch_input_cmd(request_id, terminal_ref, state, ctrl_tx, |reply| {
                TerminalCmd::InputPaste {
                    client_id,
                    expected_inc: terminal_ref.incarnation,
                    data,
                    reply,
                }
            })
            .await;
        }

        Message::InputKey {
            terminal_ref,
            key,
            modifiers,
            event_kind,
        } => {
            let allow_kitty_keyboard = negotiated_caps.contains(Capabilities::KITTY_KEYBOARD);
            dispatch_input_cmd(request_id, terminal_ref, state, ctrl_tx, |reply| {
                TerminalCmd::InputKey {
                    client_id,
                    expected_inc: terminal_ref.incarnation,
                    key,
                    modifiers,
                    event_kind,
                    allow_kitty_keyboard,
                    reply,
                }
            })
            .await;
        }

        Message::InputMouse {
            terminal_ref,
            kind,
            button,
            col,
            row,
            modifiers,
        } => {
            dispatch_input_cmd(request_id, terminal_ref, state, ctrl_tx, |reply| {
                TerminalCmd::InputMouse {
                    client_id,
                    expected_inc: terminal_ref.incarnation,
                    kind,
                    button,
                    col,
                    row,
                    modifiers,
                    reply,
                }
            })
            .await;
        }

        Message::InputFocus {
            terminal_ref,
            focused,
        } => {
            dispatch_input_cmd(request_id, terminal_ref, state, ctrl_tx, |reply| {
                TerminalCmd::InputFocus {
                    client_id,
                    expected_inc: terminal_ref.incarnation,
                    focused,
                    reply,
                }
            })
            .await;
        }

        Message::ScrollbackGet {
            terminal_ref,
            anchor,
            limit,
        } => {
            let Some(handle) = state.get_terminal(terminal_ref.terminal_id) else {
                send_err(
                    ctrl_tx,
                    request_id,
                    ErrorCode::TerminalNotFound,
                    Some(terminal_ref),
                    format!("terminal {} not found", terminal_ref.terminal_id.0),
                )
                .await;
                return;
            };

            let include_hyperlinks = negotiated_caps.contains(Capabilities::EVENTS_HYPERLINKS);
            let (tx, rx) = oneshot::channel();
            if let Err((code, detail)) = handle
                .send_cmd(TerminalCmd::ScrollbackGet {
                    expected_inc: terminal_ref.incarnation,
                    anchor,
                    limit,
                    include_hyperlinks,
                    reply: tx,
                })
                .await
            {
                send_err(ctrl_tx, request_id, code, Some(terminal_ref), detail).await;
                return;
            }

            match rx.await {
                Ok(Ok(page)) => {
                    let _ = ctrl_tx.send((request_id, page)).await;
                }
                Ok(Err((code, detail))) => {
                    send_err(ctrl_tx, request_id, code, Some(terminal_ref), detail).await;
                }
                Err(_) => {
                    send_err(
                        ctrl_tx,
                        request_id,
                        ErrorCode::TerminalNotFound,
                        Some(terminal_ref),
                        format!("terminal {} closed", terminal_ref.terminal_id.0),
                    )
                    .await;
                }
            }
        }

        Message::Resize {
            terminal_ref,
            cols,
            rows,
            cell_width_px,
            cell_height_px,
        } => {
            if let Err(err) = validate_grid_dims(cols, rows) {
                send_err(
                    ctrl_tx,
                    request_id,
                    ErrorCode::InvalidArgument,
                    Some(terminal_ref),
                    err.to_string(),
                )
                .await;
                return;
            }
            dispatch_input_cmd(request_id, terminal_ref, state, ctrl_tx, |reply| {
                TerminalCmd::Resize {
                    client_id,
                    expected_inc: terminal_ref.incarnation,
                    cols,
                    rows,
                    cell_width_px,
                    cell_height_px,
                    reply,
                }
            })
            .await;
            wake_writer.notify_one();
        }

        other => {
            send_err(
                ctrl_tx,
                request_id,
                ErrorCode::InvalidOpcode,
                None,
                format!("unexpected client message {:?}", other.opcode()),
            )
            .await;
        }
    }
}

async fn dispatch_input_cmd<F>(
    request_id: u32,
    terminal_ref: TerminalRef,
    state: &Arc<DaemonState>,
    ctrl_tx: &mpsc::Sender<(u32, Message)>,
    build_cmd: F,
) where
    F: FnOnce(oneshot::Sender<Result<(), (ErrorCode, String)>>) -> TerminalCmd,
{
    let Some(handle) = state.get_terminal(terminal_ref.terminal_id) else {
        send_err(
            ctrl_tx,
            request_id,
            ErrorCode::TerminalNotFound,
            Some(terminal_ref),
            format!("terminal {} not found", terminal_ref.terminal_id.0),
        )
        .await;
        return;
    };

    let (tx, rx) = oneshot::channel();
    if let Err((code, detail)) = handle.send_cmd(build_cmd(tx)).await {
        send_err(ctrl_tx, request_id, code, Some(terminal_ref), detail).await;
        return;
    }

    match rx.await {
        Ok(Ok(())) => {
            let _ = ctrl_tx.send((request_id, Message::Ok)).await;
        }
        Ok(Err((code, detail))) => {
            send_err(ctrl_tx, request_id, code, Some(terminal_ref), detail).await;
        }
        Err(_) => {
            send_err(
                ctrl_tx,
                request_id,
                ErrorCode::TerminalNotFound,
                Some(terminal_ref),
                format!("terminal {} closed", terminal_ref.terminal_id.0),
            )
            .await;
        }
    }
}

fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
