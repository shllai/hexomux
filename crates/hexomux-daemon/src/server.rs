use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hexomux_proto::{
    bind_unix_listener, validate_grid_dims, Capabilities, ErrorCode, FragmentReassembler, Frame,
    FrameHeader, Incarnation, LifecycleEvent, Message, ProtocolError, SubscribeFlags,
    SubscriptionPriority, TerminalEvent, TerminalId, TerminalInfo, TerminalRef, TerminalState,
    WaitStatus, DEFAULT_MAX_FRAME_PAYLOAD_LEN, FRAME_HEADER_LEN, MAX_FRAME_PAYLOAD_LEN,
    MAX_PASTE_LEN, MIN_FRAME_PAYLOAD_LEN, PROTOCOL_VERSION_V1,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot, Notify};

use crate::manifest::{filter_env_for_manifest, split_spawn_env, Manifest, TerminalDescriptor};
use crate::scheduler::{
    downgrade_grid_message, BackpressureConfig, ClientInbox, ClientSub, OutboundStager,
    SchedulerMetricsSnapshot, StagingBudget,
};
use crate::shard::{
    LifecycleBus, ScrollbackLimits, SequencedLifecycleEvent, SequencedTerminalEvent, ShardPool,
    SpawnSpec, StateChangeEvent, TerminalCmd, TerminalHandle,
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
    pub backpressure: BackpressureConfig,
    pub metrics_path: Option<PathBuf>,
    /// Additional env var names or prefix patterns (`FOO*`) excluded from persisted `manifest.json`
    /// descriptors (still delivered to the spawned child PTY).
    pub manifest_exclude_env: Vec<String>,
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
            backpressure: BackpressureConfig::default(),
            metrics_path: None,
            manifest_exclude_env: Vec::new(),
        }
    }
}

struct DaemonState {
    terminals: RwLock<HashMap<TerminalId, Arc<TerminalHandle>>>,
    manifest: Mutex<Manifest>,
    manifest_path: Option<PathBuf>,
    manifest_exclude_env: Vec<String>,
    metrics_path: Option<PathBuf>,
    shards: ShardPool,
    lifecycle: LifecycleBus,
    max_frame_payload_len: u32,
    default_fps: u16,
    backpressure: BackpressureConfig,
    budget: Arc<StagingBudget>,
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

    fn write_metrics_atomic(&self) {
        let Some(ref path) = self.metrics_path else {
            return;
        };
        let snap = self.budget.snapshot();
        let Ok(json) = serde_json::to_vec_pretty(&snap) else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, &json).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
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

    /// Return a point-in-time snapshot of scheduler queue peaks, staging memory, coalescing,
    /// laggard resyncs, and stalled-reader disconnects.
    pub fn metrics_snapshot(&self) -> SchedulerMetricsSnapshot {
        self.state.budget.snapshot()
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

    let abs_socket_path = if config.socket_path.is_absolute() {
        config.socket_path.clone()
    } else {
        std::env::current_dir()
            .map(|dir| dir.join(&config.socket_path))
            .unwrap_or_else(|_| config.socket_path.clone())
    };
    let lifecycle = LifecycleBus::new();
    let shards = ShardPool::with_options(
        config.num_shards,
        config.scrollback_limits,
        abs_socket_path,
        lifecycle.clone(),
    )?;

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

    let budget = Arc::new(StagingBudget::new(&config.backpressure));

    let state = Arc::new(DaemonState {
        terminals: RwLock::new(initial_terminals),
        manifest: Mutex::new(manifest),
        manifest_path: config.manifest_path,
        manifest_exclude_env: config.manifest_exclude_env,
        metrics_path: config.metrics_path,
        shards,
        lifecycle,
        max_frame_payload_len: config
            .max_frame_payload_len
            .clamp(MIN_FRAME_PAYLOAD_LEN, MAX_FRAME_PAYLOAD_LEN),
        default_fps: config.default_fps.max(1),
        backpressure: config.backpressure,
        budget,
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
    let mut metrics_sig_task: Option<tokio::task::JoinHandle<()>> = None;

    if install_signals {
        let sig_state = Arc::clone(&state);
        tokio::spawn(async move {
            wait_for_shutdown_signal().await;
            sig_state.shutdown.store(true, Ordering::SeqCst);
            sig_state.shutdown_notify.notify_waiters();
        });

        #[cfg(unix)]
        if state.metrics_path.is_some() {
            let m_state = Arc::clone(&state);
            metrics_sig_task = Some(tokio::spawn(async move {
                if let Ok(mut sigusr1) =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::user_defined1())
                {
                    loop {
                        tokio::select! {
                            _ = m_state.shutdown_notify.notified() => break,
                            _ = sigusr1.recv() => {
                                m_state.write_metrics_atomic();
                            }
                        }
                    }
                }
            }));
        }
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
    if let Some(t) = metrics_sig_task {
        t.abort();
    }
    for task in client_tasks {
        task.abort();
    }
    cleanup_daemon(state, sock_path).await;
}

async fn cleanup_daemon(state: Arc<DaemonState>, sock_path: &Path) {
    state.write_metrics_atomic();
    // Checkpoint live CWD and terminal dimensions into the manifest BEFORE terminating child
    // processes so restorable descriptors reflect the latest working directory on restart.
    let handles: Vec<Arc<TerminalHandle>> = {
        let guard = state.terminals.read().unwrap_or_else(|e| e.into_inner());
        guard.values().cloned().collect()
    };
    if state.manifest_path.is_some() && !handles.is_empty() {
        let mut updates: Vec<(TerminalId, String, u16, u16)> = Vec::with_capacity(handles.len());
        for handle in &handles {
            let (tx, rx) = oneshot::channel();
            if handle
                .send_cmd(TerminalCmd::SnapshotLiveState { reply: tx })
                .await
                .is_ok()
            {
                if let Ok(Ok((cwd, cols, rows))) =
                    tokio::time::timeout(Duration::from_millis(500), rx).await
                {
                    updates.push((handle.terminal_id, cwd, cols, rows));
                }
            }
        }
        if !updates.is_empty() {
            let mut m = state.manifest.lock().unwrap_or_else(|e| e.into_inner());
            let mut changed = false;
            for (tid, cwd, cols, rows) in updates {
                if let Some(desc) = m.terminals.iter_mut().find(|d| d.terminal_id == tid.0) {
                    if !cwd.is_empty() && desc.cwd != cwd {
                        desc.cwd = cwd;
                        changed = true;
                    }
                    if desc.cols != cols || desc.rows != rows {
                        desc.cols = cols;
                        desc.rows = rows;
                        changed = true;
                    }
                }
            }
            if changed {
                if let Err((_, detail)) = state.save_manifest_locked(&m) {
                    eprintln!("hexomuxd: failed to checkpoint manifest on shutdown: {detail}");
                }
            }
        }
    }
    // Gracefully terminate and reap all running child processes while leaving manifest intact on disk.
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

fn encode_frame_bytes(frame: &Frame, max_frame_payload: u32) -> Result<Vec<u8>, ProtocolError> {
    let effective_max = max_frame_payload.min(MAX_FRAME_PAYLOAD_LEN);
    if frame.header.payload_len > effective_max {
        return Err(ProtocolError::FrameTooLarge {
            len: frame.header.payload_len,
            max: effective_max,
        });
    }
    let hdr = frame.header.encode();
    let mut out = Vec::with_capacity(FRAME_HEADER_LEN + frame.payload.len());
    out.extend_from_slice(&hdr);
    out.extend_from_slice(&frame.payload);
    Ok(out)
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
        let bytes = encode_frame_bytes(frame, max_frame_payload)?;
        writer.write_all(&bytes).await?;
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

/// Ordered control replies, terminal events, and immediate snapshots serialized strictly on the
/// single per-client writer task.
enum CtrlItem {
    Msg(u32, Message),
    ImmediateSnapshot(TerminalId),
}

async fn enqueue_ctrl(
    ctrl_tx: &mpsc::Sender<CtrlItem>,
    item: CtrlItem,
    state: &DaemonState,
    client_closed: &AtomicBool,
    inbox: &ClientInbox,
) -> bool {
    if client_closed.load(Ordering::Relaxed) {
        return false;
    }
    let res = tokio::time::timeout(
        state.backpressure.stalled_writer_timeout,
        ctrl_tx.send(item),
    )
    .await;
    match res {
        Ok(Ok(())) => {
            let depth = ctrl_tx.max_capacity().saturating_sub(ctrl_tx.capacity());
            state.budget.record_ctrl_queue_len(depth);
            true
        }
        Ok(Err(_)) => false,
        Err(_) => {
            state.budget.record_stalled_disconnect();
            client_closed.store(true, Ordering::SeqCst);
            inbox.wake();
            false
        }
    }
}

async fn handle_client(stream: UnixStream, state: Arc<DaemonState>) {
    let sndbuf = state.backpressure.socket_send_buffer_bytes;
    if sndbuf > 0 {
        let _ = rustix::net::sockopt::set_socket_send_buffer_size(&stream, sndbuf);
    }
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

    // 2. Active session: bounded ordered control/event queue + per-terminal indexed dirty inbox
    let client_id = state.next_client_id.fetch_add(1, Ordering::Relaxed);
    let queue_cap = state.backpressure.per_client_event_queue_limit.max(16);
    let (ctrl_tx, ctrl_rx) = mpsc::channel::<CtrlItem>(queue_cap);
    let inbox = Arc::new(ClientInbox::new(client_id, Arc::clone(&state.budget)));
    let client_closed = Arc::new(AtomicBool::new(false));

    // Forward global TerminalStateChanged broadcasts to this client's bounded ordered queue.
    // Visual coalescing NEVER drops ordered lifecycle events; if a stalled reader overflows its
    // bounded ordered queue, disconnect that reader cleanly without affecting healthy siblings.
    let mut state_ev_rx = state.shards.subscribe_state_events();
    let ev_ctrl_tx = ctrl_tx.clone();
    let ev_closed = Arc::clone(&client_closed);
    let ev_inbox = Arc::clone(&inbox);
    let ev_budget = Arc::clone(&state.budget);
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
                    match ev_ctrl_tx.try_send(CtrlItem::Msg(
                        0,
                        Message::TerminalStateChanged {
                            terminal_ref,
                            state: new_state.downgrade_for_caps(negotiated_caps),
                        },
                    )) {
                        Ok(()) => {
                            let depth = ev_ctrl_tx
                                .max_capacity()
                                .saturating_sub(ev_ctrl_tx.capacity());
                            ev_budget.record_ctrl_queue_len(depth);
                        }
                        Err(mpsc::error::TrySendError::Full(_)) => {
                            ev_budget.record_stalled_disconnect();
                            ev_closed.store(true, Ordering::SeqCst);
                            ev_inbox.wake();
                            break;
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => break,
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    // Spawn outbound writer task
    let w_inbox = Arc::clone(&inbox);
    let w_closed = Arc::clone(&client_closed);
    let w_state = Arc::clone(&state);
    let w_stream_id = Arc::clone(&stream_id_gen);
    let writer_task = tokio::spawn(async move {
        writer_loop(
            writer,
            ctrl_rx,
            w_inbox,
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
    let mut lifecycle_task: Option<tokio::task::JoinHandle<()>> = None;
    while !state.shutdown.load(Ordering::Relaxed) && !client_closed.load(Ordering::Relaxed) {
        let frame = match tokio::select! {
            res = read_frame_async(&mut reader, negotiated_max_frame) => res,
            _ = state.shutdown_notify.notified() => break,
        } {
            Ok(f) => f,
            Err(ProtocolError::Io(_)) => {
                // Client disconnected cleanly or abruptly; leave all running terminals alive!
                break;
            }
            Err(err) => {
                let _ = enqueue_ctrl(
                    &ctrl_tx,
                    CtrlItem::Msg(
                        0,
                        Message::Error {
                            code: ErrorCode::InvalidFrame,
                            terminal_ref: None,
                            message: err.to_string(),
                        },
                    ),
                    &state,
                    &client_closed,
                    &inbox,
                )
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
                &state,
                &client_closed,
                &inbox,
            )
            .await;
            continue;
        }

        let reassembled = match in_reassembler.push(frame) {
            Ok(Some(r)) => r,
            Ok(None) => continue,
            Err(err) => {
                let _ = enqueue_ctrl(
                    &ctrl_tx,
                    CtrlItem::Msg(
                        0,
                        Message::Error {
                            code: ErrorCode::InvalidFrame,
                            terminal_ref: None,
                            message: err.to_string(),
                        },
                    ),
                    &state,
                    &client_closed,
                    &inbox,
                )
                .await;
                break;
            }
        };

        let (request_id, msg) = match Message::from_reassembled(&reassembled) {
            Ok(pair) => pair,
            Err(err) => {
                let _ = enqueue_ctrl(
                    &ctrl_tx,
                    CtrlItem::Msg(
                        reassembled.request_id,
                        Message::Error {
                            code: ErrorCode::InvalidFrame,
                            terminal_ref: None,
                            message: err.to_string(),
                        },
                    ),
                    &state,
                    &client_closed,
                    &inbox,
                )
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
            &inbox,
            &ctrl_tx,
            &client_closed,
            &mut lifecycle_task,
        )
        .await;
    }

    if let Some(t) = lifecycle_task.take() {
        t.abort();
    }

    // Release per-terminal subscriber index entries & interactive ownership on disconnect
    let subscribed_handles = inbox.drain_all();
    for handle in subscribed_handles {
        handle.unregister_subscriber_inbox(client_id);
        let _ = handle
            .send_cmd(TerminalCmd::UnregisterSubscriber { client_id })
            .await;
    }

    ev_task.abort();
    drop(ctrl_tx);
    client_closed.store(true, Ordering::SeqCst);
    inbox.wake();
    let _ = writer_task.await;
}

enum FlushOutcome {
    Drained,
    WouldBlock,
    Disconnected,
}

fn try_flush_nonblocking(writer: &OwnedWriteHalf, stager: &mut OutboundStager) -> FlushOutcome {
    while let Some(slice) = stager.front_slice() {
        match writer.try_write(slice) {
            Ok(0) => return FlushOutcome::Disconnected,
            Ok(n) => stager.consume(n),
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                return FlushOutcome::WouldBlock;
            }
            Err(_) => return FlushOutcome::Disconnected,
        }
    }
    FlushOutcome::Drained
}

async fn wait_and_flush_once(
    writer: &OwnedWriteHalf,
    stager: &mut OutboundStager,
    stall_since: &mut Option<Instant>,
    stall_timeout: Duration,
    state: &DaemonState,
) -> Result<(), ()> {
    let started = *stall_since.get_or_insert_with(Instant::now);
    let elapsed = started.elapsed();
    if elapsed >= stall_timeout {
        state.budget.record_stalled_disconnect();
        return Err(());
    }
    let remaining = stall_timeout - elapsed;
    tokio::select! {
        _ = state.shutdown_notify.notified() => Err(()),
        res = tokio::time::timeout(remaining, writer.writable()) => {
            match res {
                Ok(Ok(())) => {
                    let before = stager.buffered_bytes();
                    match try_flush_nonblocking(writer, stager) {
                        FlushOutcome::Drained => {
                            *stall_since = None;
                            Ok(())
                        }
                        FlushOutcome::WouldBlock => {
                            if stager.buffered_bytes() < before {
                                *stall_since = None;
                            }
                            Ok(())
                        }
                        FlushOutcome::Disconnected => Err(()),
                    }
                }
                Ok(Err(_)) => Err(()),
                Err(_) => {
                    state.budget.record_stalled_disconnect();
                    Err(())
                }
            }
        }
    }
}

/// Stage `bytes` into `stager` under per-client + global memory bounds, flushing the socket (up to
/// `stall_timeout`) if staging memory is currently full.
async fn stage_bytes_bounded(
    mut bytes: Vec<u8>,
    writer: &OwnedWriteHalf,
    stager: &mut OutboundStager,
    stall_since: &mut Option<Instant>,
    stall_timeout: Duration,
    state: &DaemonState,
) -> Result<(), ()> {
    loop {
        match stager.try_push(bytes) {
            Ok(()) => return Ok(()),
            Err(returned) => {
                bytes = returned;
                if bytes.len() > state.budget.per_client_limit() {
                    // Single frame exceeds configured per-client staging cap.
                    return Err(());
                }
                if !stager.is_empty() {
                    match try_flush_nonblocking(writer, stager) {
                        FlushOutcome::Drained => {
                            *stall_since = None;
                            continue;
                        }
                        FlushOutcome::WouldBlock => {
                            wait_and_flush_once(writer, stager, stall_since, stall_timeout, state)
                                .await?;
                        }
                        FlushOutcome::Disconnected => return Err(()),
                    }
                } else {
                    // Global staging ceiling reached due to other clients; wait briefly bounded by stall_timeout.
                    let started = *stall_since.get_or_insert_with(Instant::now);
                    if started.elapsed() >= stall_timeout {
                        state.budget.record_stalled_disconnect();
                        return Err(());
                    }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            }
        }
    }
}

/// Push pre-encoded wire frames into `stager` (if single-frame) or `pending_fragments` so control
/// replies and `High`-priority updates can interleave between fragments.
#[allow(clippy::too_many_arguments)]
async fn enqueue_frames_for_write(
    request_id: u32,
    frames: Vec<Frame>,
    writer: &OwnedWriteHalf,
    stager: &mut OutboundStager,
    pending_fragments: &mut VecDeque<Frame>,
    max_frame_payload: u32,
    allow_fragmentation: bool,
    stream_id_gen: &AtomicU32,
    stall_since: &mut Option<Instant>,
    stall_timeout: Duration,
    state: &DaemonState,
    flush_immediately: bool,
) -> Result<(), ()> {
    if frames.len() > 1 && !allow_fragmentation {
        let err = Message::Error {
            code: ErrorCode::LimitExceeded,
            terminal_ref: None,
            message: format!(
                "message requires fragmentation ({} frames) but CAP_FRAGMENTATION was not negotiated",
                frames.len()
            ),
        };
        let sid = stream_id_gen.fetch_add(1, Ordering::Relaxed).max(1);
        if let Ok(err_frames) = err.to_frames(request_id, max_frame_payload, sid) {
            for ef in &err_frames {
                if let Ok(bytes) = encode_frame_bytes(ef, max_frame_payload) {
                    stage_bytes_bounded(bytes, writer, stager, stall_since, stall_timeout, state)
                        .await?;
                }
            }
        }
    } else if frames.len() == 1 {
        if let Ok(bytes) = encode_frame_bytes(&frames[0], max_frame_payload) {
            stage_bytes_bounded(bytes, writer, stager, stall_since, stall_timeout, state).await?;
        }
    } else {
        // Stage first fragment immediately and queue remaining fragments for interleaved draining.
        let mut iter = frames.into_iter();
        if let Some(first) = iter.next() {
            if let Ok(bytes) = encode_frame_bytes(&first, max_frame_payload) {
                stage_bytes_bounded(bytes, writer, stager, stall_since, stall_timeout, state)
                    .await?;
            }
        }
        pending_fragments.extend(iter);
    }

    if flush_immediately || stager.buffered_bytes() >= 4096 {
        match try_flush_nonblocking(writer, stager) {
            FlushOutcome::Drained => {
                *stall_since = None;
            }
            FlushOutcome::WouldBlock => {
                let _ = stall_since.get_or_insert_with(Instant::now);
            }
            FlushOutcome::Disconnected => return Err(()),
        }
    }
    Ok(())
}

/// Encode `msg` into wire frames and push either directly into `stager` (if single-frame) or into
/// `pending_fragments` so control replies and `High`-priority updates can interleave between fragments.
#[allow(clippy::too_many_arguments)]
async fn enqueue_message_for_write(
    request_id: u32,
    msg: &Message,
    writer: &OwnedWriteHalf,
    stager: &mut OutboundStager,
    pending_fragments: &mut VecDeque<Frame>,
    max_frame_payload: u32,
    allow_fragmentation: bool,
    stream_id_gen: &AtomicU32,
    stall_since: &mut Option<Instant>,
    stall_timeout: Duration,
    state: &DaemonState,
    flush_immediately: bool,
) -> Result<(), ()> {
    let stream_id = stream_id_gen.fetch_add(1, Ordering::Relaxed).max(1);
    let frames = match msg.to_frames(request_id, max_frame_payload, stream_id) {
        Ok(f) => f,
        Err(_) => return Ok(()),
    };
    enqueue_frames_for_write(
        request_id,
        frames,
        writer,
        stager,
        pending_fragments,
        max_frame_payload,
        allow_fragmentation,
        stream_id_gen,
        stall_since,
        stall_timeout,
        state,
        flush_immediately,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn writer_loop(
    writer: OwnedWriteHalf,
    mut ctrl_rx: mpsc::Receiver<CtrlItem>,
    inbox: Arc<ClientInbox>,
    state: Arc<DaemonState>,
    negotiated_caps: Capabilities,
    max_frame_payload: u32,
    stream_id_gen: Arc<AtomicU32>,
    client_closed: Arc<AtomicBool>,
) {
    let allow_fragmentation = negotiated_caps.contains(Capabilities::FRAGMENTATION);
    let stall_timeout = state.backpressure.stalled_writer_timeout;
    let laggard_seq_gap = state.backpressure.laggard_resync_seq_gap;
    let mut stager = OutboundStager::new(Arc::clone(&state.budget), inbox.client_staging_bytes());
    let mut pending_fragments: VecDeque<Frame> = VecDeque::new();
    let mut stall_since: Option<Instant> = None;

    while !state.shutdown.load(Ordering::Relaxed) && !client_closed.load(Ordering::Relaxed) {
        // 1. Always drain ordered high-priority control replies, events, and explicit resync snapshots first.
        let mut drained_ctrl = false;
        while let Ok(item) = ctrl_rx.try_recv() {
            drained_ctrl = true;
            match item {
                CtrlItem::Msg(req_id, msg) => {
                    if enqueue_message_for_write(
                        req_id,
                        &msg,
                        &writer,
                        &mut stager,
                        &mut pending_fragments,
                        max_frame_payload,
                        allow_fragmentation,
                        &stream_id_gen,
                        &mut stall_since,
                        stall_timeout,
                        &state,
                        true,
                    )
                    .await
                    .is_err()
                    {
                        client_closed.store(true, Ordering::SeqCst);
                        return;
                    }
                }
                CtrlItem::ImmediateSnapshot(tid) => {
                    let sid = stream_id_gen.fetch_add(1, Ordering::Relaxed).max(1);
                    if let Some(Ok(frames)) = inbox.take_immediate_snapshot_frames(
                        tid,
                        Instant::now(),
                        negotiated_caps,
                        max_frame_payload,
                        sid,
                    ) {
                        if enqueue_frames_for_write(
                            0,
                            frames,
                            &writer,
                            &mut stager,
                            &mut pending_fragments,
                            max_frame_payload,
                            allow_fragmentation,
                            &stream_id_gen,
                            &mut stall_since,
                            stall_timeout,
                            &state,
                            true,
                        )
                        .await
                        .is_err()
                        {
                            client_closed.store(true, Ordering::SeqCst);
                            return;
                        }
                    }
                }
            }
        }
        if drained_ctrl {
            continue;
        }

        // 2. Backpressure soft-watermark check: if socket is backed up, flush before encoding more
        // visual grid frames so superseded dirty rows remain coalesced in O(1) memory!
        if stager.buffered_bytes() >= stager.visual_soft_limit() {
            match try_flush_nonblocking(&writer, &mut stager) {
                FlushOutcome::Drained => {
                    stall_since = None;
                }
                FlushOutcome::WouldBlock => {
                    if wait_and_flush_once(
                        &writer,
                        &mut stager,
                        &mut stall_since,
                        stall_timeout,
                        &state,
                    )
                    .await
                    .is_err()
                    {
                        client_closed.store(true, Ordering::SeqCst);
                        return;
                    }
                    continue;
                }
                FlushOutcome::Disconnected => {
                    client_closed.store(true, Ordering::SeqCst);
                    return;
                }
            }
        }

        // 3. If a multi-frame message is mid-flight, interleave any High-priority focused frame
        // between fragments; otherwise stage the next fragment.
        if !pending_fragments.is_empty() {
            if inbox.has_high_priority_ready() {
                let (maybe_high, _) = inbox.pop_next_due(Instant::now(), laggard_seq_gap, true);
                if let Some(work) = maybe_high {
                    let prio = work.priority;
                    let sid = stream_id_gen.fetch_add(1, Ordering::Relaxed).max(1);
                    if let Some(Ok(frames)) =
                        work.encode_frames(negotiated_caps, max_frame_payload, sid)
                    {
                        state.budget.record_frame_sent(prio);
                        for f in frames {
                            if let Ok(bytes) = encode_frame_bytes(&f, max_frame_payload) {
                                if stage_bytes_bounded(
                                    bytes,
                                    &writer,
                                    &mut stager,
                                    &mut stall_since,
                                    stall_timeout,
                                    &state,
                                )
                                .await
                                .is_err()
                                {
                                    client_closed.store(true, Ordering::SeqCst);
                                    return;
                                }
                            }
                        }
                        let _ = try_flush_nonblocking(&writer, &mut stager);
                    }
                    continue;
                }
            }

            if let Some(frag) = pending_fragments.pop_front() {
                if let Ok(bytes) = encode_frame_bytes(&frag, max_frame_payload) {
                    if stage_bytes_bounded(
                        bytes,
                        &writer,
                        &mut stager,
                        &mut stall_since,
                        stall_timeout,
                        &state,
                    )
                    .await
                    .is_err()
                    {
                        client_closed.store(true, Ordering::SeqCst);
                        return;
                    }
                }
                match try_flush_nonblocking(&writer, &mut stager) {
                    FlushOutcome::Drained => stall_since = None,
                    FlushOutcome::WouldBlock => {
                        let _ = stall_since.get_or_insert_with(Instant::now);
                    }
                    FlushOutcome::Disconnected => {
                        client_closed.store(true, Ordering::SeqCst);
                        return;
                    }
                }
                continue;
            }
        }

        // 4. Pop ONE highest-priority due visual frame (`High` > `Normal` > `Low`, round-robin per tier)
        // so control replies and focused keystroke echoes NEVER wait behind 255 background siblings.
        let now = Instant::now();
        let (maybe_work, next_throttled) = inbox.pop_next_due(now, laggard_seq_gap, false);
        if let Some(work) = maybe_work {
            let prio = work.priority;
            let sid = stream_id_gen.fetch_add(1, Ordering::Relaxed).max(1);
            if let Some(Ok(frames)) = work.encode_frames(negotiated_caps, max_frame_payload, sid) {
                state.budget.record_frame_sent(prio);
                let flush_now = prio == SubscriptionPriority::High;
                if enqueue_frames_for_write(
                    0,
                    frames,
                    &writer,
                    &mut stager,
                    &mut pending_fragments,
                    max_frame_payload,
                    allow_fragmentation,
                    &stream_id_gen,
                    &mut stall_since,
                    stall_timeout,
                    &state,
                    flush_now,
                )
                .await
                .is_err()
                {
                    client_closed.store(true, Ordering::SeqCst);
                    return;
                }
            }
            continue;
        }

        // 5. No immediately due frames: flush any remaining staged bytes first.
        if !stager.is_empty() {
            match try_flush_nonblocking(&writer, &mut stager) {
                FlushOutcome::Drained => {
                    stall_since = None;
                }
                FlushOutcome::WouldBlock => {
                    if wait_and_flush_once(
                        &writer,
                        &mut stager,
                        &mut stall_since,
                        stall_timeout,
                        &state,
                    )
                    .await
                    .is_err()
                    {
                        client_closed.store(true, Ordering::SeqCst);
                        return;
                    }
                    continue;
                }
                FlushOutcome::Disconnected => {
                    client_closed.store(true, Ordering::SeqCst);
                    return;
                }
            }
        }

        // 6. Sleep with ZERO periodic timers / ZERO global scans when idle!
        let maybe_ctrl_item = match next_throttled {
            None => {
                tokio::select! {
                    maybe_ctrl = ctrl_rx.recv() => Some(maybe_ctrl),
                    _ = inbox.notified() => None,
                    _ = state.shutdown_notify.notified() => return,
                }
            }
            Some(deadline) => {
                tokio::select! {
                    maybe_ctrl = ctrl_rx.recv() => Some(maybe_ctrl),
                    _ = inbox.notified() => None,
                    _ = tokio::time::sleep_until(deadline.into()) => None,
                    _ = state.shutdown_notify.notified() => return,
                }
            }
        };
        if let Some(maybe_ctrl) = maybe_ctrl_item {
            let Some(item) = maybe_ctrl else {
                client_closed.store(true, Ordering::SeqCst);
                return;
            };
            match item {
                CtrlItem::Msg(req_id, msg) => {
                    if enqueue_message_for_write(
                        req_id,
                        &msg,
                        &writer,
                        &mut stager,
                        &mut pending_fragments,
                        max_frame_payload,
                        allow_fragmentation,
                        &stream_id_gen,
                        &mut stall_since,
                        stall_timeout,
                        &state,
                        true,
                    )
                    .await
                    .is_err()
                    {
                        client_closed.store(true, Ordering::SeqCst);
                        return;
                    }
                }
                CtrlItem::ImmediateSnapshot(tid) => {
                    let sid = stream_id_gen.fetch_add(1, Ordering::Relaxed).max(1);
                    if let Some(Ok(frames)) = inbox.take_immediate_snapshot_frames(
                        tid,
                        Instant::now(),
                        negotiated_caps,
                        max_frame_payload,
                        sid,
                    ) {
                        if enqueue_frames_for_write(
                            0,
                            frames,
                            &writer,
                            &mut stager,
                            &mut pending_fragments,
                            max_frame_payload,
                            allow_fragmentation,
                            &stream_id_gen,
                            &mut stall_since,
                            stall_timeout,
                            &state,
                            true,
                        )
                        .await
                        .is_err()
                        {
                            client_closed.store(true, Ordering::SeqCst);
                            return;
                        }
                    }
                }
            }
        }
    }

    // Drain any final queued control/error frames (e.g. InvalidFrame before closing the connection).
    while let Ok(item) = ctrl_rx.try_recv() {
        if let CtrlItem::Msg(req_id, msg) = item {
            if enqueue_message_for_write(
                req_id,
                &msg,
                &writer,
                &mut stager,
                &mut pending_fragments,
                max_frame_payload,
                allow_fragmentation,
                &stream_id_gen,
                &mut stall_since,
                stall_timeout,
                &state,
                true,
            )
            .await
            .is_err()
            {
                break;
            }
        }
    }
    let _ = try_flush_nonblocking(&writer, &mut stager);
}

#[allow(clippy::too_many_arguments)]
async fn send_err(
    ctrl_tx: &mpsc::Sender<CtrlItem>,
    request_id: u32,
    code: ErrorCode,
    terminal_ref: Option<TerminalRef>,
    message: String,
    state: &DaemonState,
    client_closed: &AtomicBool,
    inbox: &ClientInbox,
) {
    let _ = enqueue_ctrl(
        ctrl_tx,
        CtrlItem::Msg(
            request_id,
            Message::Error {
                code,
                terminal_ref,
                message,
            },
        ),
        state,
        client_closed,
        inbox,
    )
    .await;
}

async fn sync_grid_if_stale(handle: &TerminalHandle) {
    if handle.is_grid_stale() {
        let (tx, rx) = oneshot::channel();
        if handle
            .send_cmd(TerminalCmd::SyncGrid { reply: tx })
            .await
            .is_ok()
        {
            let _ = rx.await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_request(
    client_id: u64,
    request_id: u32,
    msg: Message,
    negotiated_caps: Capabilities,
    state: &Arc<DaemonState>,
    inbox: &Arc<ClientInbox>,
    ctrl_tx: &mpsc::Sender<CtrlItem>,
    client_closed: &Arc<AtomicBool>,
    lifecycle_task: &mut Option<tokio::task::JoinHandle<()>>,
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
            state,
            client_closed,
            inbox,
        )
        .await;
        return;
    }

    match msg {
        Message::Ping {
            nonce,
            timestamp_us,
        } => {
            let _ = enqueue_ctrl(
                ctrl_tx,
                CtrlItem::Msg(
                    request_id,
                    Message::Pong {
                        nonce,
                        timestamp_us,
                    },
                ),
                state,
                client_closed,
                inbox,
            )
            .await;
        }

        Message::TerminalList => {
            let mut terminals = state.list_terminals();
            for info in &mut terminals {
                info.downgrade_for_caps(negotiated_caps);
            }
            let _ = enqueue_ctrl(
                ctrl_tx,
                CtrlItem::Msg(request_id, Message::TerminalListResponse { terminals }),
                state,
                client_closed,
                inbox,
            )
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
                    state,
                    client_closed,
                    inbox,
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

            let split = split_spawn_env(env, &state.manifest_exclude_env);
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
                env: split.child_env,
                labels: split.labels.clone(),
                cols,
                rows,
            };

            match state.shards.spawn_live(tid, inc, created_at_ms, spec).await {
                Ok(handle) => {
                    let mut info = handle.info();
                    let desc = TerminalDescriptor {
                        terminal_id: tid_raw,
                        incarnation: inc.0,
                        cwd: resolved_cwd,
                        argv: resolved_argv,
                        env: split.persisted_env,
                        cols,
                        rows,
                        labels: split.labels,
                        created_at_ms,
                    };

                    let save_res = {
                        let mut m = state.manifest.lock().unwrap_or_else(|e| e.into_inner());
                        m.upsert(desc);
                        state.save_manifest_locked(&m)
                    };
                    if let Err((code, detail)) = save_res {
                        eprintln!(
                            "hexomuxd: failed to persist manifest on create of terminal {tid_raw}: {detail}"
                        );
                        let (c_tx, c_rx) = oneshot::channel();
                        let _ = handle
                            .send_cmd(TerminalCmd::Close {
                                expected_inc: None,
                                force: true,
                                reply: c_tx,
                            })
                            .await;
                        let _ = c_rx.await;
                        send_err(
                            ctrl_tx,
                            request_id,
                            code,
                            None,
                            detail,
                            state,
                            client_closed,
                            inbox,
                        )
                        .await;
                        return;
                    }

                    state
                        .terminals
                        .write()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(tid, handle);

                    state
                        .lifecycle
                        .emit(LifecycleEvent::Created { info: info.clone() });

                    info.downgrade_for_caps(negotiated_caps);
                    let _ = enqueue_ctrl(
                        ctrl_tx,
                        CtrlItem::Msg(request_id, Message::TerminalCreateResponse { info }),
                        state,
                        client_closed,
                        inbox,
                    )
                    .await;
                }
                Err((code, detail)) => {
                    send_err(
                        ctrl_tx,
                        request_id,
                        code,
                        None,
                        detail,
                        state,
                        client_closed,
                        inbox,
                    )
                    .await;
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
                    state,
                    client_closed,
                    inbox,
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
                send_err(
                    ctrl_tx,
                    request_id,
                    code,
                    Some(terminal_ref),
                    detail,
                    state,
                    client_closed,
                    inbox,
                )
                .await;
                return;
            }

            match rx.await {
                Ok(Ok(())) => {
                    state
                        .terminals
                        .write()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&terminal_ref.terminal_id);
                    if let Some(sub_h) = inbox.remove_subscription(terminal_ref.terminal_id) {
                        sub_h.unregister_subscriber_inbox(client_id);
                    }
                    let save_res = {
                        let mut m = state.manifest.lock().unwrap_or_else(|e| e.into_inner());
                        m.remove(terminal_ref.terminal_id.0);
                        state.save_manifest_locked(&m)
                    };
                    state
                        .lifecycle
                        .emit(LifecycleEvent::Closed { terminal_ref });
                    if let Err((code, detail)) = save_res {
                        eprintln!(
                            "hexomuxd: failed to persist manifest on close of terminal {}: {detail}",
                            terminal_ref.terminal_id.0
                        );
                        send_err(
                            ctrl_tx,
                            request_id,
                            code,
                            Some(terminal_ref),
                            detail,
                            state,
                            client_closed,
                            inbox,
                        )
                        .await;
                        return;
                    }
                    let _ = enqueue_ctrl(
                        ctrl_tx,
                        CtrlItem::Msg(request_id, Message::Ok),
                        state,
                        client_closed,
                        inbox,
                    )
                    .await;
                }
                Ok(Err((code, detail))) => {
                    send_err(
                        ctrl_tx,
                        request_id,
                        code,
                        Some(terminal_ref),
                        detail,
                        state,
                        client_closed,
                        inbox,
                    )
                    .await;
                }
                Err(_) => {
                    send_err(
                        ctrl_tx,
                        request_id,
                        ErrorCode::Internal,
                        Some(terminal_ref),
                        "terminal actor closed unexpectedly".into(),
                        state,
                        client_closed,
                        inbox,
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
                    state,
                    client_closed,
                    inbox,
                )
                .await;
                return;
            };

            let saved = {
                let m = state.manifest.lock().unwrap_or_else(|e| e.into_inner());
                m.get(terminal_ref.terminal_id.0).cloned()
            };

            let cur_info = handle.info();
            let split = split_spawn_env(env, &state.manifest_exclude_env);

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

            let (resolved_child_env, resolved_persisted_env) = if !split.child_env.is_empty() {
                (split.child_env, split.persisted_env)
            } else {
                let fallback = saved.as_ref().map(|d| d.env.clone()).unwrap_or_default();
                let sanitized =
                    filter_env_for_manifest(&fallback, &[], &state.manifest_exclude_env);
                (fallback, sanitized)
            };

            let mut resolved_labels = saved.as_ref().map(|d| d.labels.clone()).unwrap_or_default();
            for (k, v) in split.labels {
                resolved_labels.insert(k, v);
            }

            let spec = SpawnSpec {
                argv: resolved_argv.clone(),
                cwd: resolved_cwd.clone(),
                env: resolved_child_env,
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
                send_err(
                    ctrl_tx,
                    request_id,
                    code,
                    Some(terminal_ref),
                    detail,
                    state,
                    client_closed,
                    inbox,
                )
                .await;
                return;
            }

            match rx.await {
                Ok(Ok(mut info)) => {
                    let save_res = {
                        let mut m = state.manifest.lock().unwrap_or_else(|e| e.into_inner());
                        let desc = TerminalDescriptor {
                            terminal_id: info.terminal_ref.terminal_id.0,
                            incarnation: info.terminal_ref.incarnation.0,
                            cwd: resolved_cwd,
                            argv: resolved_argv,
                            env: resolved_persisted_env,
                            cols: info.cols,
                            rows: info.rows,
                            labels: resolved_labels,
                            created_at_ms: info.created_at_ms,
                        };
                        m.upsert(desc);
                        state.save_manifest_locked(&m)
                    };

                    inbox.on_respawn(terminal_ref.terminal_id, info.terminal_ref.incarnation);
                    state
                        .lifecycle
                        .emit(LifecycleEvent::Respawned { info: info.clone() });

                    if let Err((code, detail)) = save_res {
                        eprintln!(
                            "hexomuxd: failed to persist manifest on respawn of terminal {}: {detail}",
                            info.terminal_ref.terminal_id.0
                        );
                        send_err(
                            ctrl_tx,
                            request_id,
                            code,
                            Some(info.terminal_ref),
                            detail,
                            state,
                            client_closed,
                            inbox,
                        )
                        .await;
                        return;
                    }

                    info.downgrade_for_caps(negotiated_caps);
                    let _ = enqueue_ctrl(
                        ctrl_tx,
                        CtrlItem::Msg(request_id, Message::TerminalRespawnResponse { info }),
                        state,
                        client_closed,
                        inbox,
                    )
                    .await;
                }
                Ok(Err((code, detail))) => {
                    send_err(
                        ctrl_tx,
                        request_id,
                        code,
                        Some(terminal_ref),
                        detail,
                        state,
                        client_closed,
                        inbox,
                    )
                    .await;
                }
                Err(_) => {
                    send_err(
                        ctrl_tx,
                        request_id,
                        ErrorCode::Internal,
                        Some(terminal_ref),
                        "terminal actor dropped respawn reply".into(),
                        state,
                        client_closed,
                        inbox,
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
                    state,
                    client_closed,
                    inbox,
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
                send_err(
                    ctrl_tx,
                    request_id,
                    code,
                    Some(terminal_ref),
                    detail,
                    state,
                    client_closed,
                    inbox,
                )
                .await;
                return;
            }
            match rx.await {
                Ok(Ok(())) => {
                    let _ = enqueue_ctrl(
                        ctrl_tx,
                        CtrlItem::Msg(request_id, Message::Ok),
                        state,
                        client_closed,
                        inbox,
                    )
                    .await;
                }
                Ok(Err((code, detail))) => {
                    send_err(
                        ctrl_tx,
                        request_id,
                        code,
                        Some(terminal_ref),
                        detail,
                        state,
                        client_closed,
                        inbox,
                    )
                    .await;
                }
                Err(_) => {
                    send_err(
                        ctrl_tx,
                        request_id,
                        ErrorCode::Internal,
                        Some(terminal_ref),
                        "terminal actor dropped signal reply".into(),
                        state,
                        client_closed,
                        inbox,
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
                    state,
                    client_closed,
                    inbox,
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
                    state,
                    client_closed,
                    inbox,
                )
                .await;
                return;
            }

            match cur_state {
                TerminalState::Exited { exit_code, signal } => {
                    let _ = enqueue_ctrl(
                        ctrl_tx,
                        CtrlItem::Msg(
                            request_id,
                            Message::TerminalWaitResponse {
                                terminal_ref,
                                status: WaitStatus::Exited { exit_code, signal },
                            },
                        ),
                        state,
                        client_closed,
                        inbox,
                    )
                    .await;
                    return;
                }
                TerminalState::Restorable => {
                    let _ = enqueue_ctrl(
                        ctrl_tx,
                        CtrlItem::Msg(
                            request_id,
                            Message::TerminalWaitResponse {
                                terminal_ref,
                                status: WaitStatus::Exited {
                                    exit_code: None,
                                    signal: None,
                                },
                            },
                        ),
                        state,
                        client_closed,
                        inbox,
                    )
                    .await;
                    return;
                }
                TerminalState::Running => {}
            }

            if timeout_ms == 0 {
                let _ = enqueue_ctrl(
                    ctrl_tx,
                    CtrlItem::Msg(
                        request_id,
                        Message::TerminalWaitResponse {
                            terminal_ref,
                            status: WaitStatus::Running,
                        },
                    ),
                    state,
                    client_closed,
                    inbox,
                )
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
                        match st {
                            TerminalState::Exited { exit_code, signal } => {
                                return Message::TerminalWaitResponse {
                                    terminal_ref,
                                    status: WaitStatus::Exited { exit_code, signal },
                                };
                            }
                            TerminalState::Restorable => {
                                return Message::TerminalWaitResponse {
                                    terminal_ref,
                                    status: WaitStatus::Exited {
                                        exit_code: None,
                                        signal: None,
                                    },
                                };
                            }
                            TerminalState::Running => {}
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
                let _ = reply_tx.send(CtrlItem::Msg(request_id, response)).await;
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
                    state,
                    client_closed,
                    inbox,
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
                    state,
                    client_closed,
                    inbox,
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
                        state,
                        client_closed,
                        inbox,
                    )
                    .await;
                    return;
                }
            }

            let explicit_read_only = flags.is_read_only();
            let take_ownership = flags.takes_ownership();
            if take_ownership && (explicit_read_only || priority != SubscriptionPriority::High) {
                send_err(
                    ctrl_tx,
                    request_id,
                    ErrorCode::InvalidArgument,
                    Some(tref),
                    "TAKE_OWNERSHIP requires priority = High and cannot be combined with READ_ONLY"
                        .into(),
                    state,
                    client_closed,
                    inbox,
                )
                .await;
                return;
            }
            let request_interactive = priority == SubscriptionPriority::High && !explicit_read_only;
            let (own_tx, own_rx) = oneshot::channel();
            if let Err((code, detail)) = handle
                .send_cmd(TerminalCmd::RegisterSubscriber {
                    client_id,
                    request_interactive,
                    take_ownership,
                    reply: own_tx,
                })
                .await
            {
                send_err(
                    ctrl_tx,
                    request_id,
                    code,
                    Some(tref),
                    detail,
                    state,
                    client_closed,
                    inbox,
                )
                .await;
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

            // Index subscription directly on this terminal (zero global scans!)
            handle.register_subscriber_inbox(
                client_id,
                Arc::downgrade(inbox),
                effective_priority,
                effective_fps,
                max_fps > 0,
            );

            // Ensure any deferred VT output accumulated while detached/paused is materialized.
            sync_grid_if_stale(&handle).await;

            // Subscribe to the separate ordered one-shot event channel BEFORE sending
            // SubscribeResponse so no post-subscribe events are missed and zero historical
            // one-shot side effects are replayed.
            let event_task = if flags.includes_events() {
                let mut ev_rx = handle.subscribe_events();
                let ev_tx = ctrl_tx.clone();
                let ev_closed = Arc::clone(client_closed);
                let ev_budget = Arc::clone(&state.budget);
                let ev_inbox = Arc::clone(inbox);
                Some(tokio::spawn(async move {
                    loop {
                        match ev_rx.recv().await {
                            Ok(SequencedTerminalEvent {
                                terminal_ref,
                                event_seq,
                                mut event,
                                owner_client_id,
                            }) => {
                                if ev_closed.load(Ordering::Relaxed) {
                                    break;
                                }
                                let req_cap = event.required_capability();
                                if !req_cap.is_empty() && !negotiated_caps.contains(req_cap) {
                                    continue;
                                }
                                if let TerminalEvent::OwnershipChanged {
                                    owner_connected,
                                    ref mut is_owner,
                                } = event
                                {
                                    *is_owner =
                                        owner_connected && owner_client_id == Some(client_id);
                                }
                                match ev_tx.try_send(CtrlItem::Msg(
                                    0,
                                    Message::TerminalEvent {
                                        terminal_ref,
                                        event_seq,
                                        event,
                                    },
                                )) {
                                    Ok(()) => {
                                        let depth =
                                            ev_tx.max_capacity().saturating_sub(ev_tx.capacity());
                                        ev_budget.record_ctrl_queue_len(depth);
                                    }
                                    Err(mpsc::error::TrySendError::Full(_)) => {
                                        ev_budget.record_stalled_disconnect();
                                        ev_closed.store(true, Ordering::SeqCst);
                                        ev_inbox.wake();
                                        break;
                                    }
                                    Err(mpsc::error::TrySendError::Closed(_)) => break,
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

            let requests_snap = flags.requests_snapshot();
            inbox.upsert_subscription(
                terminal_id,
                ClientSub {
                    handle: Arc::clone(&handle),
                    incarnation: tref.incarnation,
                    priority: effective_priority,
                    explicit_read_only,
                    effective_max_fps: effective_fps,
                    explicit_fps: max_fps > 0,
                    last_sent_seq: 0,
                    last_sent_at: Instant::now(),
                    force_snapshot: !requests_snap,
                    dirty: !requests_snap,
                    urgent: !requests_snap,
                    in_queue: false,
                    echo_boost_until: None,
                    event_task,
                },
            );

            let _ = enqueue_ctrl(
                ctrl_tx,
                CtrlItem::Msg(
                    request_id,
                    Message::SubscribeResponse {
                        terminal_ref: tref,
                        priority: effective_priority,
                        effective_max_fps: effective_fps,
                    },
                ),
                state,
                client_closed,
                inbox,
            )
            .await;
            if requests_snap {
                let _ = enqueue_ctrl(
                    ctrl_tx,
                    CtrlItem::ImmediateSnapshot(terminal_id),
                    state,
                    client_closed,
                    inbox,
                )
                .await;
            }
            let _ = SubscribeFlags::NONE;
        }

        Message::Unsubscribe { terminal_id } => {
            if let Some(handle) = inbox.remove_subscription(terminal_id) {
                handle.unregister_subscriber_inbox(client_id);
                let _ = handle
                    .send_cmd(TerminalCmd::UnregisterSubscriber { client_id })
                    .await;
            }
            let _ = enqueue_ctrl(
                ctrl_tx,
                CtrlItem::Msg(request_id, Message::Ok),
                state,
                client_closed,
                inbox,
            )
            .await;
        }

        Message::Resync { terminal_ref, .. } => {
            let Some(handle) = state.get_terminal(terminal_ref.terminal_id) else {
                send_err(
                    ctrl_tx,
                    request_id,
                    ErrorCode::TerminalNotFound,
                    Some(terminal_ref),
                    format!("terminal {} not found", terminal_ref.terminal_id.0),
                    state,
                    client_closed,
                    inbox,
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
                    state,
                    client_closed,
                    inbox,
                )
                .await;
                return;
            }

            sync_grid_if_stale(&handle).await;

            let _ = enqueue_ctrl(
                ctrl_tx,
                CtrlItem::Msg(request_id, Message::Ok),
                state,
                client_closed,
                inbox,
            )
            .await;

            if inbox.get_sub_meta(terminal_ref.terminal_id).is_some() {
                let _ = enqueue_ctrl(
                    ctrl_tx,
                    CtrlItem::ImmediateSnapshot(terminal_ref.terminal_id),
                    state,
                    client_closed,
                    inbox,
                )
                .await;
            } else {
                let mut snap = handle.grid_snapshot().snapshot_message(cur_ref);
                downgrade_grid_message(&mut snap, negotiated_caps);
                let _ = enqueue_ctrl(ctrl_tx, CtrlItem::Msg(0, snap), state, client_closed, inbox)
                    .await;
            }
        }

        Message::SetPriority {
            terminal_id,
            priority,
            max_fps,
        } => {
            let Some((handle, explicit_read_only, _)) = inbox.get_sub_meta(terminal_id) else {
                send_err(
                    ctrl_tx,
                    request_id,
                    ErrorCode::TerminalNotFound,
                    None,
                    format!("not subscribed to terminal {}", terminal_id.0),
                    state,
                    client_closed,
                    inbox,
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
                    take_ownership: false,
                    reply: own_tx,
                })
                .await;
            let granted_owner = own_rx.await.unwrap_or(false);
            let effective_priority = if request_interactive && !granted_owner {
                SubscriptionPriority::Normal
            } else {
                priority
            };

            if let Some(eff_fps) = inbox.update_priority(terminal_id, effective_priority, max_fps) {
                let explicit = if max_fps > 0 { Some(true) } else { None };
                handle.update_subscriber_priority(client_id, effective_priority, eff_fps, explicit);
                if effective_priority != SubscriptionPriority::Paused {
                    sync_grid_if_stale(&handle).await;
                }
            }
            let _ = enqueue_ctrl(
                ctrl_tx,
                CtrlItem::Msg(request_id, Message::Ok),
                state,
                client_closed,
                inbox,
            )
            .await;
        }

        Message::InputRaw {
            terminal_ref,
            bytes,
        } => {
            inbox.boost_focused_input(terminal_ref.terminal_id);
            dispatch_input_cmd(
                request_id,
                terminal_ref,
                state,
                ctrl_tx,
                client_closed,
                inbox,
                |reply| TerminalCmd::InputRaw {
                    client_id,
                    expected_inc: terminal_ref.incarnation,
                    bytes,
                    reply,
                },
            )
            .await;
        }

        Message::InputText { terminal_ref, text } => {
            inbox.boost_focused_input(terminal_ref.terminal_id);
            dispatch_input_cmd(
                request_id,
                terminal_ref,
                state,
                ctrl_tx,
                client_closed,
                inbox,
                |reply| TerminalCmd::InputRaw {
                    client_id,
                    expected_inc: terminal_ref.incarnation,
                    bytes: text.into_bytes(),
                    reply,
                },
            )
            .await;
        }

        Message::InputPaste { terminal_ref, data } => {
            inbox.boost_focused_input(terminal_ref.terminal_id);
            dispatch_input_cmd(
                request_id,
                terminal_ref,
                state,
                ctrl_tx,
                client_closed,
                inbox,
                |reply| TerminalCmd::InputPaste {
                    client_id,
                    expected_inc: terminal_ref.incarnation,
                    data,
                    reply,
                },
            )
            .await;
        }

        Message::InputKey {
            terminal_ref,
            key,
            modifiers,
            event_kind,
        } => {
            inbox.boost_focused_input(terminal_ref.terminal_id);
            let allow_kitty_keyboard = negotiated_caps.contains(Capabilities::KITTY_KEYBOARD);
            dispatch_input_cmd(
                request_id,
                terminal_ref,
                state,
                ctrl_tx,
                client_closed,
                inbox,
                |reply| TerminalCmd::InputKey {
                    client_id,
                    expected_inc: terminal_ref.incarnation,
                    key,
                    modifiers,
                    event_kind,
                    allow_kitty_keyboard,
                    reply,
                },
            )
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
            inbox.boost_focused_input(terminal_ref.terminal_id);
            dispatch_input_cmd(
                request_id,
                terminal_ref,
                state,
                ctrl_tx,
                client_closed,
                inbox,
                |reply| TerminalCmd::InputMouse {
                    client_id,
                    expected_inc: terminal_ref.incarnation,
                    kind,
                    button,
                    col,
                    row,
                    modifiers,
                    reply,
                },
            )
            .await;
        }

        Message::InputFocus {
            terminal_ref,
            focused,
        } => {
            inbox.boost_focused_input(terminal_ref.terminal_id);
            dispatch_input_cmd(
                request_id,
                terminal_ref,
                state,
                ctrl_tx,
                client_closed,
                inbox,
                |reply| TerminalCmd::InputFocus {
                    client_id,
                    expected_inc: terminal_ref.incarnation,
                    focused,
                    reply,
                },
            )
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
                    state,
                    client_closed,
                    inbox,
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
                send_err(
                    ctrl_tx,
                    request_id,
                    code,
                    Some(terminal_ref),
                    detail,
                    state,
                    client_closed,
                    inbox,
                )
                .await;
                return;
            }

            match rx.await {
                Ok(Ok(page)) => {
                    let _ = enqueue_ctrl(
                        ctrl_tx,
                        CtrlItem::Msg(request_id, page),
                        state,
                        client_closed,
                        inbox,
                    )
                    .await;
                }
                Ok(Err((code, detail))) => {
                    send_err(
                        ctrl_tx,
                        request_id,
                        code,
                        Some(terminal_ref),
                        detail,
                        state,
                        client_closed,
                        inbox,
                    )
                    .await;
                }
                Err(_) => {
                    send_err(
                        ctrl_tx,
                        request_id,
                        ErrorCode::TerminalNotFound,
                        Some(terminal_ref),
                        format!("terminal {} closed", terminal_ref.terminal_id.0),
                        state,
                        client_closed,
                        inbox,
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
                    state,
                    client_closed,
                    inbox,
                )
                .await;
                return;
            }
            dispatch_input_cmd(
                request_id,
                terminal_ref,
                state,
                ctrl_tx,
                client_closed,
                inbox,
                |reply| TerminalCmd::Resize {
                    client_id,
                    expected_inc: terminal_ref.incarnation,
                    cols,
                    rows,
                    cell_width_px,
                    cell_height_px,
                    reply,
                },
            )
            .await;
        }

        Message::TerminalDescribe {
            terminal_id,
            incarnation,
        } => {
            let Some(handle) = state.get_terminal(terminal_id) else {
                send_err(
                    ctrl_tx,
                    request_id,
                    ErrorCode::TerminalNotFound,
                    None,
                    format!("terminal {} not found", terminal_id.0),
                    state,
                    client_closed,
                    inbox,
                )
                .await;
                return;
            };
            let (tx, rx) = oneshot::channel();
            if let Err((code, detail)) = handle
                .send_cmd(TerminalCmd::Describe {
                    expected_inc: incarnation,
                    reply: tx,
                })
                .await
            {
                send_err(
                    ctrl_tx,
                    request_id,
                    code,
                    None,
                    detail,
                    state,
                    client_closed,
                    inbox,
                )
                .await;
                return;
            }
            match rx.await {
                Ok(Ok(mut details)) => {
                    details.downgrade_for_caps(negotiated_caps);
                    let _ = enqueue_ctrl(
                        ctrl_tx,
                        CtrlItem::Msg(request_id, Message::TerminalDescribeResponse { details }),
                        state,
                        client_closed,
                        inbox,
                    )
                    .await;
                }
                Ok(Err((code, detail))) => {
                    send_err(
                        ctrl_tx,
                        request_id,
                        code,
                        Some(handle.current_ref()),
                        detail,
                        state,
                        client_closed,
                        inbox,
                    )
                    .await;
                }
                Err(_) => {
                    send_err(
                        ctrl_tx,
                        request_id,
                        ErrorCode::TerminalNotFound,
                        None,
                        format!("terminal {} closed", terminal_id.0),
                        state,
                        client_closed,
                        inbox,
                    )
                    .await;
                }
            }
        }

        Message::TerminalSetLabels {
            terminal_id,
            incarnation,
            replace,
            set,
            remove,
        } => {
            let Some(handle) = state.get_terminal(terminal_id) else {
                send_err(
                    ctrl_tx,
                    request_id,
                    ErrorCode::TerminalNotFound,
                    None,
                    format!("terminal {} not found", terminal_id.0),
                    state,
                    client_closed,
                    inbox,
                )
                .await;
                return;
            };
            let (tx, rx) = oneshot::channel();
            if let Err((code, detail)) = handle
                .send_cmd(TerminalCmd::SetLabels {
                    expected_inc: incarnation,
                    replace,
                    set,
                    remove,
                    reply: tx,
                })
                .await
            {
                send_err(
                    ctrl_tx,
                    request_id,
                    code,
                    None,
                    detail,
                    state,
                    client_closed,
                    inbox,
                )
                .await;
                return;
            }
            match rx.await {
                Ok(Ok(updated_labels)) => {
                    let save_res = {
                        let mut m = state.manifest.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(desc) = m
                            .terminals
                            .iter_mut()
                            .find(|d| d.terminal_id == terminal_id.0)
                        {
                            desc.labels = updated_labels;
                            state.save_manifest_locked(&m)
                        } else {
                            Ok(())
                        }
                    };
                    if let Err((code, detail)) = save_res {
                        eprintln!(
                            "hexomuxd: failed to persist manifest on set_labels of terminal {}: {detail}",
                            terminal_id.0
                        );
                        send_err(
                            ctrl_tx,
                            request_id,
                            code,
                            Some(handle.current_ref()),
                            detail,
                            state,
                            client_closed,
                            inbox,
                        )
                        .await;
                        return;
                    }
                    let _ = enqueue_ctrl(
                        ctrl_tx,
                        CtrlItem::Msg(request_id, Message::Ok),
                        state,
                        client_closed,
                        inbox,
                    )
                    .await;
                }
                Ok(Err((code, detail))) => {
                    send_err(
                        ctrl_tx,
                        request_id,
                        code,
                        Some(handle.current_ref()),
                        detail,
                        state,
                        client_closed,
                        inbox,
                    )
                    .await;
                }
                Err(_) => {
                    send_err(
                        ctrl_tx,
                        request_id,
                        ErrorCode::TerminalNotFound,
                        None,
                        format!("terminal {} closed", terminal_id.0),
                        state,
                        client_closed,
                        inbox,
                    )
                    .await;
                }
            }
        }

        Message::SubscribeLifecycle => {
            if lifecycle_task.is_none() {
                let mut lc_rx = state.lifecycle.subscribe();
                let lc_ctrl_tx = ctrl_tx.clone();
                let lc_closed = Arc::clone(client_closed);
                let lc_inbox = Arc::clone(inbox);
                let lc_budget = Arc::clone(&state.budget);
                *lifecycle_task = Some(tokio::spawn(async move {
                    loop {
                        match lc_rx.recv().await {
                            Ok(SequencedLifecycleEvent { seq, mut event }) => {
                                if lc_closed.load(Ordering::Relaxed) {
                                    break;
                                }
                                event.downgrade_for_caps(negotiated_caps);
                                match lc_ctrl_tx.try_send(CtrlItem::Msg(
                                    0,
                                    Message::LifecycleEvent { seq, event },
                                )) {
                                    Ok(()) => {
                                        let depth = lc_ctrl_tx
                                            .max_capacity()
                                            .saturating_sub(lc_ctrl_tx.capacity());
                                        lc_budget.record_ctrl_queue_len(depth);
                                    }
                                    Err(mpsc::error::TrySendError::Full(_)) => {
                                        lc_budget.record_stalled_disconnect();
                                        lc_closed.store(true, Ordering::SeqCst);
                                        lc_inbox.wake();
                                        break;
                                    }
                                    Err(mpsc::error::TrySendError::Closed(_)) => break,
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }));
            }
            let _ = enqueue_ctrl(
                ctrl_tx,
                CtrlItem::Msg(request_id, Message::Ok),
                state,
                client_closed,
                inbox,
            )
            .await;
        }

        Message::UnsubscribeLifecycle => {
            if let Some(t) = lifecycle_task.take() {
                t.abort();
            }
            let _ = enqueue_ctrl(
                ctrl_tx,
                CtrlItem::Msg(request_id, Message::Ok),
                state,
                client_closed,
                inbox,
            )
            .await;
        }

        other => {
            send_err(
                ctrl_tx,
                request_id,
                ErrorCode::InvalidOpcode,
                None,
                format!("unexpected client message {:?}", other.opcode()),
                state,
                client_closed,
                inbox,
            )
            .await;
        }
    }
}

async fn dispatch_input_cmd<F>(
    request_id: u32,
    terminal_ref: TerminalRef,
    state: &Arc<DaemonState>,
    ctrl_tx: &mpsc::Sender<CtrlItem>,
    client_closed: &AtomicBool,
    inbox: &ClientInbox,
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
            state,
            client_closed,
            inbox,
        )
        .await;
        return;
    };

    let (tx, rx) = oneshot::channel();
    if let Err((code, detail)) = handle.send_cmd(build_cmd(tx)).await {
        send_err(
            ctrl_tx,
            request_id,
            code,
            Some(terminal_ref),
            detail,
            state,
            client_closed,
            inbox,
        )
        .await;
        return;
    }

    match rx.await {
        Ok(Ok(())) => {
            let _ = enqueue_ctrl(
                ctrl_tx,
                CtrlItem::Msg(request_id, Message::Ok),
                state,
                client_closed,
                inbox,
            )
            .await;
        }
        Ok(Err((code, detail))) => {
            send_err(
                ctrl_tx,
                request_id,
                code,
                Some(terminal_ref),
                detail,
                state,
                client_closed,
                inbox,
            )
            .await;
        }
        Err(_) => {
            send_err(
                ctrl_tx,
                request_id,
                ErrorCode::TerminalNotFound,
                Some(terminal_ref),
                format!("terminal {} closed", terminal_ref.terminal_id.0),
                state,
                client_closed,
                inbox,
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
