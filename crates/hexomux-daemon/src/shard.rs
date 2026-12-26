use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use hexomux_proto::{
    ErrorCode, Incarnation, KeyCode, KeyEventKind, Message, Modifiers, MouseButton, MouseEventKind,
    ScrollbackAnchor, SignalKind, TerminalEvent, TerminalId, TerminalInfo, TerminalRef,
    TerminalState, MAX_PASTE_LEN,
};
use pty_process::{OwnedReadPty, OwnedWritePty, Size};
use rustix::process::{kill_process, kill_process_group, Pid, Signal};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{broadcast, mpsc, oneshot, watch, Notify};
use tokio::task::LocalSet;

use crate::manifest::TerminalDescriptor;
use crate::vt::{
    CanonicalGrid, VtEngine, DEFAULT_MAX_SCROLLBACK_BYTES, DEFAULT_MAX_SCROLLBACK_LINES,
};

/// Maximum buffered outbound bytes queued for a single PTY master before applying backpressure.
const MAX_PENDING_PTY_WRITE_BYTES: usize = 1024 * 1024;
/// Maximum time to hold frame publication during DEC mode 2026 synchronized output.
const SYNC_OUTPUT_HOLD_TIMEOUT: Duration = Duration::from_millis(100);
/// Maximum time to drain remaining kernel PTY bytes after child exit before marking `Exited`.
const POST_EXIT_DRAIN_TIMEOUT: Duration = Duration::from_millis(150);
/// Grace period after `SIGHUP` before escalating to `SIGKILL` on graceful close/shutdown.
const CLOSE_GRACE_PERIOD: Duration = Duration::from_millis(200);

/// Broadcast event emitted whenever a terminal transitions lifecycle state (`Running` <-> `Exited`).
#[derive(Debug, Clone, Copy)]
pub struct StateChangeEvent {
    pub terminal_ref: TerminalRef,
    pub state: TerminalState,
}

/// Ordered one-shot terminal event delivered on a dedicated per-terminal channel separate from
/// coalesced visual grid frames so `RESYNC` never replays side effects.
#[derive(Debug, Clone)]
pub struct SequencedTerminalEvent {
    pub terminal_ref: TerminalRef,
    pub event_seq: u64,
    pub event: TerminalEvent,
}

/// Configurable per-terminal scrollback bounds passed to each `VtEngine`.
#[derive(Debug, Clone, Copy)]
pub struct ScrollbackLimits {
    pub max_bytes: usize,
    pub max_lines: Option<usize>,
}

impl Default for ScrollbackLimits {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_SCROLLBACK_BYTES,
            max_lines: Some(DEFAULT_MAX_SCROLLBACK_LINES),
        }
    }
}

#[derive(Debug, Clone)]
struct TerminalMeta {
    incarnation: Incarnation,
    state: TerminalState,
    cols: u16,
    rows: u16,
    title: String,
}

/// Thread-safe handle to a terminal's latest published canonical grid, metadata, and command channel.
pub struct TerminalHandle {
    pub terminal_id: TerminalId,
    pub created_at_ms: u64,
    meta: RwLock<TerminalMeta>,
    grid: RwLock<Arc<CanonicalGrid>>,
    grid_tx: watch::Sender<u64>,
    grid_wake: Arc<Notify>,
    state_tx: watch::Sender<(Incarnation, TerminalState)>,
    event_tx: broadcast::Sender<SequencedTerminalEvent>,
    cmd_tx: mpsc::Sender<TerminalCmd>,
}

impl TerminalHandle {
    pub fn info(&self) -> TerminalInfo {
        let meta = self.meta.read().unwrap_or_else(|e| e.into_inner());
        TerminalInfo {
            terminal_ref: TerminalRef {
                terminal_id: self.terminal_id,
                incarnation: meta.incarnation,
            },
            cols: meta.cols,
            rows: meta.rows,
            state: meta.state,
            title: meta.title.clone(),
            created_at_ms: self.created_at_ms,
        }
    }

    pub fn current_ref(&self) -> TerminalRef {
        let meta = self.meta.read().unwrap_or_else(|e| e.into_inner());
        TerminalRef {
            terminal_id: self.terminal_id,
            incarnation: meta.incarnation,
        }
    }

    pub fn current_state(&self) -> (Incarnation, TerminalState) {
        let meta = self.meta.read().unwrap_or_else(|e| e.into_inner());
        (meta.incarnation, meta.state)
    }

    pub fn grid_snapshot(&self) -> Arc<CanonicalGrid> {
        Arc::clone(&self.grid.read().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn subscribe_grid(&self) -> watch::Receiver<u64> {
        self.grid_tx.subscribe()
    }

    pub fn subscribe_state(&self) -> watch::Receiver<(Incarnation, TerminalState)> {
        self.state_tx.subscribe()
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<SequencedTerminalEvent> {
        self.event_tx.subscribe()
    }

    fn emit_events(
        &self,
        incarnation: Incarnation,
        event_seq: &mut u64,
        events: Vec<TerminalEvent>,
    ) {
        if events.is_empty() {
            return;
        }
        let terminal_ref = TerminalRef {
            terminal_id: self.terminal_id,
            incarnation,
        };
        for event in events {
            *event_seq = event_seq.saturating_add(1);
            let _ = self.event_tx.send(SequencedTerminalEvent {
                terminal_ref,
                event_seq: *event_seq,
                event,
            });
        }
    }

    pub async fn send_cmd(&self, cmd: TerminalCmd) -> Result<(), (ErrorCode, String)> {
        self.cmd_tx.send(cmd).await.map_err(|_| {
            (
                ErrorCode::TerminalNotFound,
                format!("terminal {} is no longer active", self.terminal_id.0),
            )
        })
    }

    fn publish_grid(&self, grid: Arc<CanonicalGrid>, generation: u64) {
        {
            let mut meta = self.meta.write().unwrap_or_else(|e| e.into_inner());
            meta.cols = grid.cols;
            meta.rows = grid.rows;
            meta.title = grid.title.clone();
        }
        {
            let mut guard = self.grid.write().unwrap_or_else(|e| e.into_inner());
            *guard = grid;
        }
        let _ = self.grid_tx.send(generation);
        self.grid_wake.notify_waiters();
    }

    fn publish_state(
        &self,
        incarnation: Incarnation,
        state: TerminalState,
        state_events: &broadcast::Sender<StateChangeEvent>,
    ) {
        {
            let mut meta = self.meta.write().unwrap_or_else(|e| e.into_inner());
            meta.incarnation = incarnation;
            meta.state = state;
        }
        let _ = self.state_tx.send((incarnation, state));
        let _ = state_events.send(StateChangeEvent {
            terminal_ref: TerminalRef {
                terminal_id: self.terminal_id,
                incarnation,
            },
            state,
        });
    }
}

/// Spawn specification for creating or respawning a terminal child process.
#[derive(Debug, Clone)]
pub struct SpawnSpec {
    pub argv: Vec<String>,
    pub cwd: String,
    pub env: Vec<(String, String)>,
    pub labels: BTreeMap<String, String>,
    pub cols: u16,
    pub rows: u16,
}

/// Commands dispatched to a specific terminal actor running on its shard's `LocalSet`.
pub enum TerminalCmd {
    /// Register or update a subscribed client's ownership role on this terminal.
    /// Replies `true` iff `client_id` holds interactive ownership after this call.
    RegisterSubscriber {
        client_id: u64,
        request_interactive: bool,
        reply: oneshot::Sender<bool>,
    },
    /// Remove a subscribed client from this terminal, releasing interactive ownership if held.
    UnregisterSubscriber { client_id: u64 },
    InputRaw {
        client_id: u64,
        expected_inc: Incarnation,
        bytes: Vec<u8>,
        reply: oneshot::Sender<Result<(), (ErrorCode, String)>>,
    },
    InputPaste {
        client_id: u64,
        expected_inc: Incarnation,
        data: Vec<u8>,
        reply: oneshot::Sender<Result<(), (ErrorCode, String)>>,
    },
    InputKey {
        client_id: u64,
        expected_inc: Incarnation,
        key: KeyCode,
        modifiers: Modifiers,
        event_kind: KeyEventKind,
        allow_kitty_keyboard: bool,
        reply: oneshot::Sender<Result<(), (ErrorCode, String)>>,
    },
    InputMouse {
        client_id: u64,
        expected_inc: Incarnation,
        kind: MouseEventKind,
        button: MouseButton,
        col: u16,
        row: u16,
        modifiers: Modifiers,
        reply: oneshot::Sender<Result<(), (ErrorCode, String)>>,
    },
    InputFocus {
        client_id: u64,
        expected_inc: Incarnation,
        focused: bool,
        reply: oneshot::Sender<Result<(), (ErrorCode, String)>>,
    },
    ScrollbackGet {
        expected_inc: Incarnation,
        anchor: ScrollbackAnchor,
        limit: u16,
        include_hyperlinks: bool,
        reply: oneshot::Sender<Result<Message, (ErrorCode, String)>>,
    },
    Resize {
        client_id: u64,
        expected_inc: Incarnation,
        cols: u16,
        rows: u16,
        cell_width_px: u16,
        cell_height_px: u16,
        reply: oneshot::Sender<Result<(), (ErrorCode, String)>>,
    },
    Signal {
        expected_inc: Incarnation,
        signal: SignalKind,
        reply: oneshot::Sender<Result<(), (ErrorCode, String)>>,
    },
    Respawn {
        expected_inc: Incarnation,
        spec: SpawnSpec,
        reply: oneshot::Sender<Result<TerminalInfo, (ErrorCode, String)>>,
    },
    Close {
        expected_inc: Option<Incarnation>,
        force: bool,
        reply: oneshot::Sender<Result<(), (ErrorCode, String)>>,
    },
}

enum ShardMsg {
    SpawnLive {
        terminal_id: TerminalId,
        incarnation: Incarnation,
        created_at_ms: u64,
        spec: SpawnSpec,
        reply: oneshot::Sender<Result<Arc<TerminalHandle>, (ErrorCode, String)>>,
    },
    LoadRestorable {
        desc: TerminalDescriptor,
        reply: oneshot::Sender<Result<Arc<TerminalHandle>, (ErrorCode, String)>>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

/// Pool of single-threaded Tokio `LocalSet` shard workers owning all `!Send` `libghostty-vt`
/// instances and async PTY actors.
pub struct ShardPool {
    shards: Vec<mpsc::UnboundedSender<ShardMsg>>,
    threads: Vec<JoinHandle<()>>,
    state_events: broadcast::Sender<StateChangeEvent>,
    grid_wake: Arc<Notify>,
}

impl ShardPool {
    pub fn new(num_shards: usize) -> io::Result<Self> {
        Self::with_scrollback_limits(num_shards, ScrollbackLimits::default())
    }

    pub fn with_scrollback_limits(
        num_shards: usize,
        scrollback_limits: ScrollbackLimits,
    ) -> io::Result<Self> {
        let count = num_shards.max(1);
        let (state_events, _) = broadcast::channel(512);
        let grid_wake = Arc::new(Notify::new());
        let mut shards = Vec::with_capacity(count);
        let mut threads = Vec::with_capacity(count);

        for idx in 0..count {
            let (tx, rx) = mpsc::unbounded_channel();
            let ev_tx = state_events.clone();
            let wake = Arc::clone(&grid_wake);
            let handle = thread::Builder::new()
                .name(format!("hexomux-shard-{idx}"))
                .spawn(move || {
                    run_shard_thread(rx, ev_tx, wake, scrollback_limits);
                })?;
            shards.push(tx);
            threads.push(handle);
        }

        Ok(Self {
            shards,
            threads,
            state_events,
            grid_wake,
        })
    }

    pub fn grid_wake(&self) -> Arc<Notify> {
        Arc::clone(&self.grid_wake)
    }

    pub fn subscribe_state_events(&self) -> broadcast::Receiver<StateChangeEvent> {
        self.state_events.subscribe()
    }

    fn shard_for(&self, terminal_id: TerminalId) -> &mpsc::UnboundedSender<ShardMsg> {
        let idx = (terminal_id.0 as usize) % self.shards.len();
        &self.shards[idx]
    }

    pub async fn spawn_live(
        &self,
        terminal_id: TerminalId,
        incarnation: Incarnation,
        created_at_ms: u64,
        spec: SpawnSpec,
    ) -> Result<Arc<TerminalHandle>, (ErrorCode, String)> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.shard_for(terminal_id)
            .send(ShardMsg::SpawnLive {
                terminal_id,
                incarnation,
                created_at_ms,
                spec,
                reply: reply_tx,
            })
            .map_err(|_| (ErrorCode::Internal, "shard worker unavailable".into()))?;
        reply_rx.await.map_err(|_| {
            (
                ErrorCode::Internal,
                "shard worker dropped spawn reply".into(),
            )
        })?
    }

    pub async fn load_restorable(
        &self,
        desc: TerminalDescriptor,
    ) -> Result<Arc<TerminalHandle>, (ErrorCode, String)> {
        let tid = desc.id();
        let (reply_tx, reply_rx) = oneshot::channel();
        self.shard_for(tid)
            .send(ShardMsg::LoadRestorable {
                desc,
                reply: reply_tx,
            })
            .map_err(|_| (ErrorCode::Internal, "shard worker unavailable".into()))?;
        reply_rx.await.map_err(|_| {
            (
                ErrorCode::Internal,
                "shard worker dropped load reply".into(),
            )
        })?
    }

    /// Gracefully terminate all running terminal children across all shards and join worker threads.
    pub fn shutdown(mut self) {
        let mut acks = Vec::with_capacity(self.shards.len());
        for shard in &self.shards {
            let (tx, rx) = oneshot::channel();
            if shard.send(ShardMsg::Shutdown { reply: tx }).is_ok() {
                acks.push(rx);
            }
        }
        for rx in acks {
            let _ = rx.blocking_recv();
        }
        self.shards.clear();
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
    }
}

fn run_shard_thread(
    mut rx: mpsc::UnboundedReceiver<ShardMsg>,
    state_events: broadcast::Sender<StateChangeEvent>,
    grid_wake: Arc<Notify>,
    scrollback_limits: ScrollbackLimits,
) {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(_) => return,
    };

    let local = LocalSet::new();
    rt.block_on(local.run_until(async move {
        let mut active_cmds: Vec<(TerminalId, mpsc::Sender<TerminalCmd>)> = Vec::new();

        while let Some(msg) = rx.recv().await {
            // Prune exited actor handles periodically.
            active_cmds.retain(|(_, tx)| !tx.is_closed());

            match msg {
                ShardMsg::SpawnLive {
                    terminal_id,
                    incarnation,
                    created_at_ms,
                    spec,
                    reply,
                } => {
                    let res = create_live_actor(
                        terminal_id,
                        incarnation,
                        created_at_ms,
                        spec,
                        scrollback_limits,
                        state_events.clone(),
                        Arc::clone(&grid_wake),
                    );
                    match res {
                        Ok((handle, cmd_tx)) => {
                            active_cmds.push((terminal_id, cmd_tx));
                            let _ = reply.send(Ok(handle));
                        }
                        Err(e) => {
                            let _ = reply.send(Err(e));
                        }
                    }
                }
                ShardMsg::LoadRestorable { desc, reply } => {
                    let res = create_restorable_actor(
                        desc,
                        scrollback_limits,
                        state_events.clone(),
                        Arc::clone(&grid_wake),
                    );
                    match res {
                        Ok((handle, cmd_tx)) => {
                            active_cmds.push((handle.terminal_id, cmd_tx));
                            let _ = reply.send(Ok(handle));
                        }
                        Err(e) => {
                            let _ = reply.send(Err(e));
                        }
                    }
                }
                ShardMsg::Shutdown { reply } => {
                    let mut close_acks = Vec::new();
                    for (_, tx) in active_cmds.drain(..) {
                        let (ack_tx, ack_rx) = oneshot::channel();
                        if tx
                            .send(TerminalCmd::Close {
                                expected_inc: None,
                                force: false,
                                reply: ack_tx,
                            })
                            .await
                            .is_ok()
                        {
                            close_acks.push(ack_rx);
                        }
                    }
                    for ack in close_acks {
                        let _ = ack.await;
                    }
                    let _ = reply.send(());
                    break;
                }
            }
        }
    }));
}

fn spawn_child_process(
    spec: &SpawnSpec,
) -> Result<(OwnedReadPty, OwnedWritePty, tokio::process::Child), (ErrorCode, String)> {
    let cwd_path = Path::new(&spec.cwd);
    if !cwd_path.is_dir() {
        return Err((
            ErrorCode::InvalidArgument,
            format!("working directory does not exist: {}", spec.cwd),
        ));
    }

    let (program, args): (String, &[String]) = if let Some((first, rest)) = spec.argv.split_first()
    {
        (first.clone(), rest)
    } else {
        let shell = std::env::var("SHELL")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/bin/sh".to_string());
        (shell, &[])
    };

    let (pty, pts) = pty_process::open()
        .map_err(|e| (ErrorCode::Internal, format!("failed to open PTY: {e}")))?;
    pty.resize(Size::new(spec.rows, spec.cols)).map_err(|e| {
        (
            ErrorCode::Internal,
            format!("failed to set initial PTY size: {e}"),
        )
    })?;

    let mut cmd = pty_process::Command::new(&program)
        .args(args)
        .current_dir(&spec.cwd)
        .env_remove("TMUX")
        .env_remove("TMUX_PANE");

    let has_term = spec.env.iter().any(|(k, _)| k == "TERM");
    let has_colorterm = spec.env.iter().any(|(k, _)| k == "COLORTERM");
    if !has_term {
        cmd = cmd.env("TERM", "xterm-256color");
    }
    if !has_colorterm {
        cmd = cmd.env("COLORTERM", "truecolor");
    }
    for (k, v) in &spec.env {
        cmd = cmd.env(k, v);
    }

    let child = cmd.spawn(pts).map_err(|e| {
        (
            ErrorCode::InvalidArgument,
            format!("failed to spawn `{program}`: {e}"),
        )
    })?;
    let (read_pty, write_pty) = pty.into_split();
    Ok((read_pty, write_pty, child))
}

fn create_live_actor(
    terminal_id: TerminalId,
    incarnation: Incarnation,
    created_at_ms: u64,
    spec: SpawnSpec,
    scrollback_limits: ScrollbackLimits,
    state_events: broadcast::Sender<StateChangeEvent>,
    grid_wake: Arc<Notify>,
) -> Result<(Arc<TerminalHandle>, mpsc::Sender<TerminalCmd>), (ErrorCode, String)> {
    let vt = VtEngine::with_scrollback_limits(
        spec.cols,
        spec.rows,
        scrollback_limits.max_bytes,
        scrollback_limits.max_lines,
    )
    .map_err(|e| (ErrorCode::Internal, e))?;
    let (read_pty, write_pty, child) = spawn_child_process(&spec)?;

    let initial_grid = Arc::new(vt.grid().clone());
    let (grid_tx, _) = watch::channel(1u64);
    let (state_tx, _) = watch::channel((incarnation, TerminalState::Running));
    let (event_tx, _) = broadcast::channel(1024);
    let (cmd_tx, cmd_rx) = mpsc::channel(128);

    let handle = Arc::new(TerminalHandle {
        terminal_id,
        created_at_ms,
        meta: RwLock::new(TerminalMeta {
            incarnation,
            state: TerminalState::Running,
            cols: spec.cols,
            rows: spec.rows,
            title: initial_grid.title.clone(),
        }),
        grid: RwLock::new(initial_grid),
        grid_tx,
        grid_wake,
        state_tx,
        event_tx,
        cmd_tx: cmd_tx.clone(),
    });

    let actor_handle = Arc::clone(&handle);
    tokio::task::spawn_local(terminal_actor(
        actor_handle,
        vt,
        incarnation,
        TerminalState::Running,
        scrollback_limits,
        Some(LiveProcess {
            read_pty,
            write_pty,
            child,
        }),
        cmd_rx,
        state_events,
    ));

    Ok((handle, cmd_tx))
}

fn create_restorable_actor(
    desc: TerminalDescriptor,
    scrollback_limits: ScrollbackLimits,
    state_events: broadcast::Sender<StateChangeEvent>,
    grid_wake: Arc<Notify>,
) -> Result<(Arc<TerminalHandle>, mpsc::Sender<TerminalCmd>), (ErrorCode, String)> {
    let vt = VtEngine::with_scrollback_limits(
        desc.cols,
        desc.rows,
        scrollback_limits.max_bytes,
        scrollback_limits.max_lines,
    )
    .map_err(|e| (ErrorCode::Internal, e))?;
    let incarnation = desc.inc();
    let state = TerminalState::Exited {
        exit_code: None,
        signal: None,
    };

    let initial_grid = Arc::new(vt.grid().clone());
    let (grid_tx, _) = watch::channel(1u64);
    let (state_tx, _) = watch::channel((incarnation, state));
    let (event_tx, _) = broadcast::channel(1024);
    let (cmd_tx, cmd_rx) = mpsc::channel(128);

    let handle = Arc::new(TerminalHandle {
        terminal_id: desc.id(),
        created_at_ms: desc.created_at_ms,
        meta: RwLock::new(TerminalMeta {
            incarnation,
            state,
            cols: desc.cols,
            rows: desc.rows,
            title: initial_grid.title.clone(),
        }),
        grid: RwLock::new(initial_grid),
        grid_tx,
        grid_wake,
        state_tx,
        event_tx,
        cmd_tx: cmd_tx.clone(),
    });

    let actor_handle = Arc::clone(&handle);
    tokio::task::spawn_local(terminal_actor(
        actor_handle,
        vt,
        incarnation,
        state,
        scrollback_limits,
        None,
        cmd_rx,
        state_events,
    ));

    Ok((handle, cmd_tx))
}

struct LiveProcess {
    read_pty: OwnedReadPty,
    write_pty: OwnedWritePty,
    child: tokio::process::Child,
}

struct WriteQueue {
    chunks: VecDeque<(Vec<u8>, usize)>,
    total_bytes: usize,
}

impl WriteQueue {
    fn new() -> Self {
        Self {
            chunks: VecDeque::new(),
            total_bytes: 0,
        }
    }

    fn clear(&mut self) {
        self.chunks.clear();
        self.total_bytes = 0;
    }

    fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    fn push(&mut self, bytes: Vec<u8>) -> Result<(), (ErrorCode, String)> {
        if bytes.is_empty() {
            return Ok(());
        }
        if self.total_bytes.saturating_add(bytes.len()) > MAX_PENDING_PTY_WRITE_BYTES {
            return Err((
                ErrorCode::LimitExceeded,
                "terminal PTY input queue full".into(),
            ));
        }
        self.total_bytes += bytes.len();
        self.chunks.push_back((bytes, 0));
        Ok(())
    }

    fn front_slice(&self) -> Option<&[u8]> {
        self.chunks.front().map(|(buf, off)| &buf[*off..])
    }

    fn consume(&mut self, n: usize) {
        if let Some((buf, off)) = self.chunks.front_mut() {
            *off += n;
            self.total_bytes = self.total_bytes.saturating_sub(n);
            if *off >= buf.len() {
                self.chunks.pop_front();
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn terminal_actor(
    handle: Arc<TerminalHandle>,
    mut vt: VtEngine,
    mut incarnation: Incarnation,
    mut state: TerminalState,
    scrollback_limits: ScrollbackLimits,
    initial_live: Option<LiveProcess>,
    mut cmd_rx: mpsc::Receiver<TerminalCmd>,
    state_events: broadcast::Sender<StateChangeEvent>,
) {
    let (mut read_pty, mut write_pty, mut child) = match initial_live {
        Some(lp) => (Some(lp.read_pty), Some(lp.write_pty), Some(lp.child)),
        None => (None, None, None),
    };
    let mut read_buf = vec![0u8; 16 * 1024];
    let mut write_queue = WriteQueue::new();
    let mut publish_gen = 1u64;
    let mut event_seq = 0u64;
    let mut pty_eof = read_pty.is_none();
    let mut sync_deadline: Option<tokio::time::Instant> = None;
    let mut interactive_owner: Option<u64> = None;
    let mut observers: HashSet<u64> = HashSet::new();

    loop {
        let can_read = read_pty.is_some() && !pty_eof;
        let can_write = write_pty.is_some() && !write_queue.is_empty();
        let has_child = child.is_some();

        tokio::select! {
            biased;

            // 1. Prioritize control commands (ownership, input, resize, signal, respawn, close)
            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    if let Some(c) = child.take() {
                        terminate_and_reap(c, true).await;
                    }
                    break;
                };

                match cmd {
                    TerminalCmd::RegisterSubscriber { client_id, request_interactive, reply } => {
                        let granted_owner = if request_interactive {
                            if interactive_owner.is_none() || interactive_owner == Some(client_id) {
                                interactive_owner = Some(client_id);
                                observers.remove(&client_id);
                                true
                            } else {
                                observers.insert(client_id);
                                false
                            }
                        } else {
                            if interactive_owner == Some(client_id) {
                                interactive_owner = None;
                            }
                            observers.insert(client_id);
                            false
                        };
                        let _ = reply.send(granted_owner);
                    }
                    TerminalCmd::UnregisterSubscriber { client_id } => {
                        if interactive_owner == Some(client_id) {
                            interactive_owner = None;
                            if vt.is_focused() && matches!(state, TerminalState::Running) {
                                let (bytes, focus_ev) = vt.encode_focus(false);
                                if !bytes.is_empty() {
                                    let _ = write_queue.push(bytes);
                                }
                                if let Some(ev) = focus_ev {
                                    handle.emit_events(incarnation, &mut event_seq, vec![ev]);
                                }
                            }
                        }
                        observers.remove(&client_id);
                    }
                    TerminalCmd::InputRaw { client_id, expected_inc, bytes, reply } => {
                        if let Err(e) = check_input_dispatch(
                            handle.terminal_id,
                            incarnation,
                            expected_inc,
                            state,
                            client_id,
                            interactive_owner,
                            &observers,
                        ) {
                            let _ = reply.send(Err(e));
                        } else {
                            let _ = reply.send(write_queue.push(bytes));
                        }
                    }
                    TerminalCmd::InputPaste { client_id, expected_inc, data, reply } => {
                        if let Err(e) = check_input_dispatch(
                            handle.terminal_id,
                            incarnation,
                            expected_inc,
                            state,
                            client_id,
                            interactive_owner,
                            &observers,
                        ) {
                            let _ = reply.send(Err(e));
                        } else if data.len() > MAX_PASTE_LEN {
                            let _ = reply.send(Err((
                                ErrorCode::LimitExceeded,
                                format!("paste payload {} bytes exceeds limit {MAX_PASTE_LEN}", data.len()),
                            )));
                        } else {
                            let formatted = vt.format_paste(&data);
                            let _ = reply.send(write_queue.push(formatted));
                        }
                    }
                    TerminalCmd::InputKey {
                        client_id,
                        expected_inc,
                        key,
                        modifiers,
                        event_kind,
                        allow_kitty_keyboard,
                        reply,
                    } => {
                        if let Err(e) = check_input_dispatch(
                            handle.terminal_id,
                            incarnation,
                            expected_inc,
                            state,
                            client_id,
                            interactive_owner,
                            &observers,
                        ) {
                            let _ = reply.send(Err(e));
                        } else {
                            match vt.encode_key(key, modifiers, event_kind, allow_kitty_keyboard) {
                                Ok(encoded) => {
                                    let _ = reply.send(write_queue.push(encoded));
                                }
                                Err(e) => {
                                    let _ = reply.send(Err((ErrorCode::Internal, e)));
                                }
                            }
                        }
                    }
                    TerminalCmd::InputMouse {
                        client_id,
                        expected_inc,
                        kind,
                        button,
                        col,
                        row,
                        modifiers,
                        reply,
                    } => {
                        if let Err(e) = check_input_dispatch(
                            handle.terminal_id,
                            incarnation,
                            expected_inc,
                            state,
                            client_id,
                            interactive_owner,
                            &observers,
                        ) {
                            let _ = reply.send(Err(e));
                        } else {
                            match vt.encode_mouse(kind, button, col, row, modifiers) {
                                Ok(encoded) => {
                                    let _ = reply.send(write_queue.push(encoded));
                                }
                                Err(e) => {
                                    let _ = reply.send(Err((ErrorCode::Internal, e)));
                                }
                            }
                        }
                    }
                    TerminalCmd::InputFocus {
                        client_id,
                        expected_inc,
                        focused,
                        reply,
                    } => {
                        if let Err(e) = check_input_dispatch(
                            handle.terminal_id,
                            incarnation,
                            expected_inc,
                            state,
                            client_id,
                            interactive_owner,
                            &observers,
                        ) {
                            let _ = reply.send(Err(e));
                        } else {
                            let (encoded, focus_ev) = vt.encode_focus(focused);
                            let res = write_queue.push(encoded);
                            if res.is_ok() {
                                if let Some(ev) = focus_ev {
                                    handle.emit_events(incarnation, &mut event_seq, vec![ev]);
                                }
                            }
                            let _ = reply.send(res);
                        }
                    }
                    TerminalCmd::ScrollbackGet {
                        expected_inc,
                        anchor,
                        limit,
                        include_hyperlinks,
                        reply,
                    } => {
                        if expected_inc != incarnation {
                            let _ = reply.send(Err(incarnation_mismatch(
                                handle.terminal_id,
                                incarnation,
                                expected_inc,
                            )));
                            continue;
                        }
                        let tref = TerminalRef {
                            terminal_id: handle.terminal_id,
                            incarnation,
                        };
                        match vt.query_scrollback(tref, anchor, limit, include_hyperlinks) {
                            Ok(page) => {
                                let _ = reply.send(Ok(page));
                            }
                            Err(e) => {
                                let _ = reply.send(Err((ErrorCode::Internal, e)));
                            }
                        }
                    }
                    TerminalCmd::Resize { client_id, expected_inc, cols, rows, cell_width_px, cell_height_px, reply } => {
                        if let Err(e) = check_resize_dispatch(
                            handle.terminal_id,
                            incarnation,
                            expected_inc,
                            state,
                            client_id,
                            interactive_owner,
                        ) {
                            let _ = reply.send(Err(e));
                            continue;
                        }
                        if let Some(ref wp) = write_pty {
                            let xpx = cell_width_px.saturating_mul(cols);
                            let ypx = cell_height_px.saturating_mul(rows);
                            let _ = wp.resize(Size::new_with_pixel(rows, cols, xpx, ypx));
                        }
                        match vt.resize(cols, rows, cell_width_px, cell_height_px) {
                            Ok((changed, events)) => {
                                handle.emit_events(incarnation, &mut event_seq, events);
                                if changed {
                                    publish_gen = publish_gen.saturating_add(1);
                                    handle.publish_grid(Arc::new(vt.grid().clone()), publish_gen);
                                }
                                let _ = reply.send(Ok(()));
                            }
                            Err(e) => {
                                let _ = reply.send(Err((ErrorCode::Internal, e)));
                            }
                        }
                    }
                    TerminalCmd::Signal { expected_inc, signal, reply } => {
                        if let Err(e) = check_running(incarnation, expected_inc, state) {
                            let _ = reply.send(Err(e));
                            continue;
                        }
                        let Some(ref c) = child else {
                            let _ = reply.send(Err((ErrorCode::TerminalExited, "terminal is not running".into())));
                            continue;
                        };
                        let res = send_signal_to_child(c, signal);
                        let _ = reply.send(res);
                    }
                    TerminalCmd::Respawn { expected_inc, spec, reply } => {
                        if expected_inc != incarnation {
                            let _ = reply.send(Err(incarnation_mismatch(handle.terminal_id, incarnation, expected_inc)));
                            continue;
                        }
                        read_pty = None;
                        write_pty = None;
                        if let Some(old_child) = child.take() {
                            terminate_and_reap(old_child, false).await;
                        }
                        write_queue.clear();
                        sync_deadline = None;

                        let new_vt = match VtEngine::with_scrollback_limits(
                            spec.cols,
                            spec.rows,
                            scrollback_limits.max_bytes,
                            scrollback_limits.max_lines,
                        ) {
                            Ok(v) => v,
                            Err(e) => {
                                let _ = reply.send(Err((ErrorCode::Internal, e)));
                                continue;
                            }
                        };
                        match spawn_child_process(&spec) {
                            Ok((new_read, new_write, new_child)) => {
                                incarnation = Incarnation(incarnation.0.saturating_add(1));
                                event_seq = 0;
                                state = TerminalState::Running;
                                vt = new_vt;
                                read_pty = Some(new_read);
                                write_pty = Some(new_write);
                                child = Some(new_child);
                                pty_eof = false;

                                publish_gen = publish_gen.saturating_add(1);
                                handle.publish_grid(Arc::new(vt.grid().clone()), publish_gen);
                                handle.publish_state(incarnation, state, &state_events);
                                let _ = reply.send(Ok(handle.info()));
                            }
                            Err(e) => {
                                let _ = reply.send(Err(e));
                            }
                        }
                    }
                    TerminalCmd::Close { expected_inc, force, reply } => {
                        if let Some(exp) = expected_inc {
                            if exp != incarnation {
                                let _ = reply.send(Err(incarnation_mismatch(handle.terminal_id, incarnation, exp)));
                                continue;
                            }
                        }
                        drop(read_pty.take());
                        drop(write_pty.take());
                        if let Some(old_child) = child.take() {
                            terminate_and_reap(old_child, force).await;
                        }
                        write_queue.clear();
                        let _ = reply.send(Ok(()));
                        break;
                    }
                }
            }

            // 2. Flush queued PTY input asynchronously without blocking reads
            write_res = async {
                let wp = write_pty.as_mut().expect("guarded by can_write");
                let slice = write_queue.front_slice().expect("guarded by can_write");
                wp.write(slice).await
            }, if can_write => {
                match write_res {
                    Ok(0) | Err(_) => {
                        write_queue.clear();
                    }
                    Ok(n) => {
                        write_queue.consume(n);
                    }
                }
            }

            // 3. Read PTY output chunks and feed libghostty-vt
            read_res = async {
                let rp = read_pty.as_mut().expect("guarded by can_read");
                rp.read(&mut read_buf).await
            }, if can_read => {
                match read_res {
                    Ok(0) => {
                        pty_eof = true;
                        if vt.is_sync_held() {
                            if let Ok((changed, events)) = vt.force_flush() {
                                handle.emit_events(incarnation, &mut event_seq, events);
                                if changed {
                                    publish_gen = publish_gen.saturating_add(1);
                                    handle.publish_grid(Arc::new(vt.grid().clone()), publish_gen);
                                }
                            }
                            sync_deadline = None;
                        }
                    }
                    Ok(n) => {
                        process_vt_bytes(
                            &mut vt,
                            &read_buf[..n],
                            &mut write_queue,
                            &handle,
                            incarnation,
                            &mut event_seq,
                            &mut publish_gen,
                            &mut sync_deadline,
                        );
                    }
                    Err(err) if is_pty_eof_error(&err) => {
                        pty_eof = true;
                        if vt.is_sync_held() {
                            if let Ok((changed, events)) = vt.force_flush() {
                                handle.emit_events(incarnation, &mut event_seq, events);
                                if changed {
                                    publish_gen = publish_gen.saturating_add(1);
                                    handle.publish_grid(Arc::new(vt.grid().clone()), publish_gen);
                                }
                            }
                            sync_deadline = None;
                        }
                    }
                    Err(_) => {
                        pty_eof = true;
                    }
                }
            }

            // 4. Synchronized output (DEC mode 2026) safety flush timer
            _ = async {
                tokio::time::sleep_until(sync_deadline.expect("guarded by is_some")).await;
            }, if sync_deadline.is_some() => {
                sync_deadline = None;
                if vt.is_sync_held() {
                    if let Ok((changed, events)) = vt.force_flush() {
                        handle.emit_events(incarnation, &mut event_seq, events);
                        if changed {
                            publish_gen = publish_gen.saturating_add(1);
                            handle.publish_grid(Arc::new(vt.grid().clone()), publish_gen);
                        }
                    }
                }
            }

            // 5. Reap child exit, drain remaining buffered PTY output, then transition to Exited
            wait_res = async {
                let c = child.as_mut().expect("guarded by has_child");
                c.wait().await
            }, if has_child => {
                let exit_state = match wait_res {
                    Ok(status) => TerminalState::Exited {
                        exit_code: status.code(),
                        signal: status.signal().map(|s| s as u32),
                    },
                    Err(_) => TerminalState::Exited {
                        exit_code: None,
                        signal: None,
                    },
                };

                child = None;
                write_pty = None;
                if let Some(mut rp) = read_pty.take() {
                    if !pty_eof {
                        drain_remaining_pty(
                            &mut rp,
                            &mut read_buf,
                            &mut vt,
                            &mut write_queue,
                            &handle,
                            incarnation,
                            &mut event_seq,
                            &mut publish_gen,
                            &mut sync_deadline,
                        ).await;
                    }
                    if vt.is_sync_held() {
                        if let Ok((changed, events)) = vt.force_flush() {
                            handle.emit_events(incarnation, &mut event_seq, events);
                            if changed {
                                publish_gen = publish_gen.saturating_add(1);
                                handle.publish_grid(Arc::new(vt.grid().clone()), publish_gen);
                            }
                        }
                        sync_deadline = None;
                    }
                }

                write_queue.clear();
                pty_eof = true;
                state = exit_state;
                handle.publish_state(incarnation, state, &state_events);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn process_vt_bytes(
    vt: &mut VtEngine,
    bytes: &[u8],
    write_queue: &mut WriteQueue,
    handle: &TerminalHandle,
    incarnation: Incarnation,
    event_seq: &mut u64,
    publish_gen: &mut u64,
    sync_deadline: &mut Option<tokio::time::Instant>,
) {
    match vt.feed(bytes) {
        Ok(step) => {
            for reply in step.pty_replies {
                let _ = write_queue.push(reply);
            }
            // Emit ordered one-shot events before publishing grid updates so HyperlinkDefine
            // enters the event channel ahead of grid frames referencing the new hyperlink_id.
            handle.emit_events(incarnation, event_seq, step.events);
            if step.sync_held {
                if sync_deadline.is_none() {
                    *sync_deadline = Some(tokio::time::Instant::now() + SYNC_OUTPUT_HOLD_TIMEOUT);
                }
            } else {
                *sync_deadline = None;
            }
            if step.grid_changed {
                *publish_gen = publish_gen.saturating_add(1);
                handle.publish_grid(Arc::new(vt.grid().clone()), *publish_gen);
            }
        }
        Err(_) => {
            // Keep terminal alive even if VT extraction encounters an unexpected error.
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn drain_remaining_pty(
    read_pty: &mut OwnedReadPty,
    read_buf: &mut [u8],
    vt: &mut VtEngine,
    write_queue: &mut WriteQueue,
    handle: &TerminalHandle,
    incarnation: Incarnation,
    event_seq: &mut u64,
    publish_gen: &mut u64,
    sync_deadline: &mut Option<tokio::time::Instant>,
) {
    let deadline = tokio::time::Instant::now() + POST_EXIT_DRAIN_TIMEOUT;
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        let remaining = deadline - now;
        match tokio::time::timeout(remaining, read_pty.read(read_buf)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => {
                process_vt_bytes(
                    vt,
                    &read_buf[..n],
                    write_queue,
                    handle,
                    incarnation,
                    event_seq,
                    publish_gen,
                    sync_deadline,
                );
            }
            Ok(Err(_)) | Err(_) => break,
        }
    }
}

fn is_pty_eof_error(err: &io::Error) -> bool {
    // On Linux, closing the slave side of a PTY yields EIO (errno 5) on the master fd.
    err.raw_os_error() == Some(5) || err.kind() == io::ErrorKind::BrokenPipe
}

fn check_input_dispatch(
    tid: TerminalId,
    current_inc: Incarnation,
    expected_inc: Incarnation,
    state: TerminalState,
    client_id: u64,
    interactive_owner: Option<u64>,
    observers: &HashSet<u64>,
) -> Result<(), (ErrorCode, String)> {
    if expected_inc != current_inc {
        return Err(incarnation_mismatch(tid, current_inc, expected_inc));
    }
    let allowed = match interactive_owner {
        Some(owner) => owner == client_id,
        None => !observers.contains(&client_id),
    };
    if !allowed {
        return Err((
            ErrorCode::ReadOnly,
            format!(
                "terminal {} input rejected: client is a read-only observer or another interactive owner is active",
                tid.0
            ),
        ));
    }
    if !matches!(state, TerminalState::Running) {
        return Err((
            ErrorCode::TerminalExited,
            format!("terminal {} process has exited", tid.0),
        ));
    }
    Ok(())
}

fn check_resize_dispatch(
    tid: TerminalId,
    current_inc: Incarnation,
    expected_inc: Incarnation,
    state: TerminalState,
    client_id: u64,
    interactive_owner: Option<u64>,
) -> Result<(), (ErrorCode, String)> {
    if expected_inc != current_inc {
        return Err(incarnation_mismatch(tid, current_inc, expected_inc));
    }
    if interactive_owner != Some(client_id) {
        return Err((
            ErrorCode::ReadOnly,
            format!(
                "terminal {} resize rejected: only the active interactive owner may resize",
                tid.0
            ),
        ));
    }
    if !matches!(state, TerminalState::Running) {
        return Err((
            ErrorCode::TerminalExited,
            format!("terminal {} process has exited", tid.0),
        ));
    }
    Ok(())
}

fn check_running(
    current_inc: Incarnation,
    expected_inc: Incarnation,
    state: TerminalState,
) -> Result<(), (ErrorCode, String)> {
    if expected_inc != current_inc {
        return Err((
            ErrorCode::IncarnationMismatch,
            format!(
                "incarnation mismatch: expected {}, got {}",
                current_inc.0, expected_inc.0
            ),
        ));
    }
    if !matches!(state, TerminalState::Running) {
        return Err((
            ErrorCode::TerminalExited,
            "terminal process has exited".into(),
        ));
    }
    Ok(())
}

fn incarnation_mismatch(
    tid: TerminalId,
    current: Incarnation,
    got: Incarnation,
) -> (ErrorCode, String) {
    (
        ErrorCode::IncarnationMismatch,
        format!(
            "incarnation mismatch for terminal {}: expected {}, got {}",
            tid.0, current.0, got.0
        ),
    )
}

fn map_signal(kind: SignalKind) -> Result<Signal, (ErrorCode, String)> {
    match kind {
        SignalKind::SigInt => Ok(Signal::INT),
        SignalKind::SigTerm => Ok(Signal::TERM),
        SignalKind::SigKill => Ok(Signal::KILL),
        SignalKind::SigHup => Ok(Signal::HUP),
        SignalKind::SigQuit => Ok(Signal::QUIT),
        SignalKind::SigStop => Ok(Signal::STOP),
        SignalKind::SigCont => Ok(Signal::CONT),
        SignalKind::SigUsr1 => Ok(Signal::USR1),
        SignalKind::SigUsr2 => Ok(Signal::USR2),
        SignalKind::Raw(num) => {
            let raw = i32::try_from(num).map_err(|_| {
                (
                    ErrorCode::InvalidArgument,
                    format!("invalid signal number {num}"),
                )
            })?;
            Signal::from_named_raw(raw).ok_or_else(|| {
                (
                    ErrorCode::InvalidArgument,
                    format!("unsupported signal number {num}"),
                )
            })
        }
    }
}

fn send_signal_to_child(
    child: &tokio::process::Child,
    kind: SignalKind,
) -> Result<(), (ErrorCode, String)> {
    let Some(raw_pid) = child.id() else {
        return Err((
            ErrorCode::TerminalExited,
            "terminal process already exited".into(),
        ));
    };
    let sig = map_signal(kind)?;
    let pid_i32 = i32::try_from(raw_pid)
        .map_err(|_| (ErrorCode::Internal, format!("invalid pid {raw_pid}")))?;
    let Some(pid) = Pid::from_raw(pid_i32) else {
        return Err((ErrorCode::Internal, "invalid child pid 0".into()));
    };

    // Child is a session/process-group leader (setsid via pty-process), so signal its group first.
    match kill_process_group(pid, sig) {
        Ok(()) => Ok(()),
        Err(rustix::io::Errno::SRCH) => match kill_process(pid, sig) {
            Ok(()) => Ok(()),
            Err(rustix::io::Errno::SRCH) => Err((
                ErrorCode::TerminalExited,
                "terminal process already exited".into(),
            )),
            Err(e) => Err((ErrorCode::Internal, format!("kill failed: {e}"))),
        },
        Err(e) => Err((ErrorCode::Internal, format!("killpg failed: {e}"))),
    }
}

async fn terminate_and_reap(mut child: tokio::process::Child, force: bool) {
    if child.try_wait().ok().flatten().is_some() {
        return;
    }

    if !force {
        let _ = send_signal_to_child(&child, SignalKind::SigHup);
        if tokio::time::timeout(CLOSE_GRACE_PERIOD, child.wait())
            .await
            .is_ok()
        {
            return;
        }
    }

    let _ = send_signal_to_child(&child, SignalKind::SigKill);
    let _ = child.kill().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
}
