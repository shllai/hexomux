use std::collections::HashMap;
use std::io::ErrorKind;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use hexomux_proto::{
    connect_unix_stream, read_frame, Capabilities, FragmentHeader, FragmentReassembler, FramedConn,
    KeyCode, KeyEventKind, Message, Modifiers, ProtocolError, SubscribeFlags, SubscriptionPriority,
    TerminalId, TerminalInfo, TerminalRef, DEFAULT_MAX_FRAME_PAYLOAD_LEN, PROTOCOL_VERSION_V1,
};

use crate::state::ViewerState;

/// Configuration for connecting [`LiveClient`] to a Wire Protocol v1 Unix socket.
#[derive(Debug, Clone)]
pub struct LiveClientConfig {
    pub socket_path: PathBuf,
    /// Maximum number of terminals to subscribe to (`0` = all listed terminals).
    pub subscribe_limit: usize,
    pub max_frame_payload_len: u32,
    pub handshake_timeout: Duration,
}

impl LiveClientConfig {
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.into(),
            subscribe_limit: 256,
            max_frame_payload_len: DEFAULT_MAX_FRAME_PAYLOAD_LEN,
            handshake_timeout: Duration::from_secs(5),
        }
    }
}

/// Asynchronous event pushed by the live socket reader thread.
#[derive(Debug)]
pub enum LiveEvent {
    Message {
        timestamp_ms: u64,
        wire_frames: usize,
        was_fragmented: bool,
        message: Message,
    },
    Disconnected(String),
}

/// Live Wire Protocol v1 client connected to a `hexomux` or `hexomux-mock-server` UDS.
pub struct LiveClient {
    config: LiveClientConfig,
    pub server_name: String,
    pub negotiated_capabilities: Capabilities,
    pub negotiated_max_frame_payload: u32,
    pub initial_terminals: Vec<TerminalInfo>,
    writer: Mutex<FramedConn<UnixStream>>,
    next_req_id: AtomicU32,
    rx: Receiver<LiveEvent>,
    stop: Arc<AtomicBool>,
    reader_thread: Option<JoinHandle<()>>,
}

impl LiveClient {
    /// Connect to `config.socket_path`, negotiate Wire Protocol v1, list & subscribe to terminals,
    /// and start the background frame reader thread.
    pub fn connect(config: &LiveClientConfig) -> Result<(Self, ViewerState), String> {
        let client = Self::establish(config)?;
        let state = ViewerState::new_live(
            config.socket_path.display().to_string(),
            client.server_name.clone(),
            client.negotiated_capabilities,
            client.negotiated_max_frame_payload,
        );
        Ok((client, state))
    }

    fn establish(config: &LiveClientConfig) -> Result<Self, String> {
        let stream = connect_unix_stream(&config.socket_path)
            .map_err(|e| format!("connect {}: {e}", config.socket_path.display()))?;
        stream
            .set_read_timeout(Some(config.handshake_timeout))
            .map_err(|e| format!("set_read_timeout: {e}"))?;
        stream
            .set_write_timeout(Some(config.handshake_timeout))
            .map_err(|e| format!("set_write_timeout: {e}"))?;

        let mut conn = FramedConn::new(stream);
        conn.set_max_frame_payload(config.max_frame_payload_len);

        // 1. Handshake
        let mut req_id = 1u32;
        conn.send_message(
            req_id,
            &Message::Hello {
                client_min_version: PROTOCOL_VERSION_V1,
                client_max_version: PROTOCOL_VERSION_V1,
                capabilities: Capabilities::ALL_V1,
                max_frame_payload_len: config.max_frame_payload_len,
                client_name: "hexomux-viewer".into(),
            },
        )
        .map_err(|e| format!("send HELLO: {e}"))?;

        let (resp_id, welcome) = conn
            .recv_message()
            .map_err(|e| format!("recv WELCOME: {e}"))?;
        if resp_id != req_id {
            return Err(format!(
                "WELCOME request_id mismatch: {resp_id} != {req_id}"
            ));
        }
        let (server_name, negotiated_capabilities, negotiated_max_frame_payload) = match welcome {
            Message::Welcome {
                negotiated_capabilities,
                max_frame_payload_len,
                server_name,
                ..
            } => (server_name, negotiated_capabilities, max_frame_payload_len),
            Message::Error { code, message, .. } => {
                return Err(format!("server rejected HELLO ({code:?}): {message}"));
            }
            other => return Err(format!("expected WELCOME, got {other:?}")),
        };
        conn.set_max_frame_payload(negotiated_max_frame_payload);
        req_id += 1;

        // 2. List terminals
        conn.send_message(req_id, &Message::TerminalList)
            .map_err(|e| format!("send TERMINAL_LIST: {e}"))?;
        let (list_id, list_msg) = conn
            .recv_message()
            .map_err(|e| format!("recv TERMINAL_LIST_RESPONSE: {e}"))?;
        if list_id != req_id {
            return Err(format!(
                "TERMINAL_LIST request_id mismatch: {list_id} != {req_id}"
            ));
        }
        let initial_terminals = match list_msg {
            Message::TerminalListResponse { terminals } => terminals,
            Message::Error { code, message, .. } => {
                return Err(format!("TERMINAL_LIST failed ({code:?}): {message}"));
            }
            other => return Err(format!("expected TERMINAL_LIST_RESPONSE, got {other:?}")),
        };
        req_id += 1;

        // 3. Subscribe to terminals (first = High priority, rest = Normal)
        let sub_count = if config.subscribe_limit == 0 {
            initial_terminals.len()
        } else {
            config.subscribe_limit.min(initial_terminals.len())
        };
        for (idx, info) in initial_terminals.iter().take(sub_count).enumerate() {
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
                    flags: SubscribeFlags(
                        SubscribeFlags::REQUEST_INITIAL_SNAPSHOT | SubscribeFlags::INCLUDE_EVENTS,
                    ),
                },
            )
            .map_err(|e| format!("send SUBSCRIBE: {e}"))?;
            req_id += 1;
        }

        // 4. Split stream for concurrent background reader + interactive writer
        let reader_stream = conn
            .stream()
            .try_clone()
            .map_err(|e| format!("clone UnixStream: {e}"))?;
        reader_stream
            .set_read_timeout(Some(Duration::from_millis(40)))
            .map_err(|e| format!("set reader timeout: {e}"))?;

        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_reader = Arc::clone(&stop);
        let start = Instant::now();
        let max_payload = negotiated_max_frame_payload;

        let reader_thread = thread::spawn(move || {
            reader_loop(reader_stream, max_payload, start, tx, stop_reader);
        });

        Ok(Self {
            config: config.clone(),
            server_name,
            negotiated_capabilities,
            negotiated_max_frame_payload,
            initial_terminals,
            writer: Mutex::new(conn),
            next_req_id: AtomicU32::new(req_id),
            rx,
            stop,
            reader_thread: Some(reader_thread),
        })
    }

    /// Re-establish the Unix domain socket connection, renegotiate Wire Protocol v1,
    /// re-subscribe to all live terminals, and update `state` seamlessly.
    pub fn reconnect(&mut self, state: &mut ViewerState) -> Result<(), String> {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
        let fresh = Self::establish(&self.config)?;
        state.mark_reconnected(
            fresh.server_name.clone(),
            fresh.negotiated_capabilities,
            fresh.negotiated_max_frame_payload,
        );
        *self = fresh;
        Ok(())
    }

    pub fn socket_label(path: &Path) -> String {
        path.display().to_string()
    }

    /// Drain all currently queued live messages into `state`. Returns how many messages were applied.
    pub fn poll_into(&mut self, state: &mut ViewerState, follow_tail: bool) -> usize {
        let mut count = 0usize;
        loop {
            match self.rx.try_recv() {
                Ok(LiveEvent::Message {
                    timestamp_ms,
                    wire_frames,
                    was_fragmented,
                    message,
                }) => {
                    state.push_live_message(
                        timestamp_ms,
                        wire_frames,
                        was_fragmented,
                        message,
                        follow_tail,
                    );
                    count += 1;
                }
                Ok(LiveEvent::Disconnected(reason)) => {
                    state.mark_disconnected(reason);
                    break;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    state.mark_disconnected("live reader closed");
                    break;
                }
            }
        }

        // Issue automatic RESYNC for any sequence gaps detected while applying updates.
        let resyncs = std::mem::take(&mut state.pending_resyncs);
        for (tref, last_seq) in resyncs {
            let _ = self.send_resync(tref, last_seq);
        }

        count
    }

    /// Block briefly waiting for the next live event (useful for headless live capture).
    pub fn wait_into(
        &mut self,
        state: &mut ViewerState,
        follow_tail: bool,
        timeout: Duration,
    ) -> usize {
        let mut count = self.poll_into(state, follow_tail);
        if count > 0 {
            return count;
        }
        match self.rx.recv_timeout(timeout) {
            Ok(LiveEvent::Message {
                timestamp_ms,
                wire_frames,
                was_fragmented,
                message,
            }) => {
                state.push_live_message(
                    timestamp_ms,
                    wire_frames,
                    was_fragmented,
                    message,
                    follow_tail,
                );
                count += 1;
                count += self.poll_into(state, follow_tail);
            }
            Ok(LiveEvent::Disconnected(reason)) => {
                state.mark_disconnected(reason);
            }
            Err(_) => {}
        }
        count
    }

    fn alloc_req_id(&self) -> u32 {
        self.next_req_id.fetch_add(1, Ordering::Relaxed)
    }

    fn send(&self, msg: &Message) -> Result<(), String> {
        let req_id = self.alloc_req_id();
        let mut guard = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .send_message(req_id, msg)
            .map_err(|e| format!("send {:?}: {e}", msg.opcode()))
    }

    pub fn send_input_text(
        &self,
        terminal_ref: TerminalRef,
        text: impl Into<String>,
    ) -> Result<(), String> {
        self.send(&Message::InputText {
            terminal_ref,
            text: text.into(),
        })
    }

    pub fn send_input_key(
        &self,
        terminal_ref: TerminalRef,
        key: KeyCode,
        modifiers: Modifiers,
        event_kind: KeyEventKind,
    ) -> Result<(), String> {
        self.send(&Message::InputKey {
            terminal_ref,
            key,
            modifiers,
            event_kind,
        })
    }

    pub fn send_resync(&self, terminal_ref: TerminalRef, last_seen_seq: u64) -> Result<(), String> {
        self.send(&Message::Resync {
            terminal_ref,
            last_seen_seq,
        })
    }

    pub fn send_resize(
        &self,
        terminal_ref: TerminalRef,
        cols: u16,
        rows: u16,
    ) -> Result<(), String> {
        self.send(&Message::Resize {
            terminal_ref,
            cols,
            rows,
            cell_width_px: 8,
            cell_height_px: 16,
        })
    }

    pub fn send_set_priority(
        &self,
        terminal_id: TerminalId,
        priority: SubscriptionPriority,
        max_fps: u16,
    ) -> Result<(), String> {
        if !self
            .negotiated_capabilities
            .contains(Capabilities::PRIORITY_SCHEDULING)
        {
            return Ok(());
        }
        self.send(&Message::SetPriority {
            terminal_id,
            priority,
            max_fps,
        })
    }
}

impl Drop for LiveClient {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
    }
}

fn reader_loop(
    mut stream: UnixStream,
    max_payload: u32,
    start: Instant,
    tx: mpsc::Sender<LiveEvent>,
    stop: Arc<AtomicBool>,
) {
    let mut reassembler = FragmentReassembler::new();
    let mut stream_frame_counts: HashMap<u32, usize> = HashMap::new();

    while !stop.load(Ordering::Relaxed) {
        match read_frame(&mut stream, max_payload) {
            Ok(frame) => {
                let is_frag = frame.header.flags.is_fragmented();
                let frag_stream_id = if is_frag {
                    match FragmentHeader::decode(&frame.payload) {
                        Ok(hdr) => {
                            let c = stream_frame_counts.entry(hdr.stream_id).or_insert(0);
                            *c += 1;
                            Some(hdr.stream_id)
                        }
                        Err(err) => {
                            let _ = tx.send(LiveEvent::Disconnected(format!(
                                "fragment header error: {err}"
                            )));
                            break;
                        }
                    }
                } else {
                    None
                };

                match reassembler.push(frame) {
                    Ok(Some(reassembled)) => match Message::from_reassembled(&reassembled) {
                        Ok((_req_id, message)) => {
                            let (wire_frames, was_fragmented) = if let Some(sid) = frag_stream_id {
                                (stream_frame_counts.remove(&sid).unwrap_or(1), true)
                            } else {
                                (1, false)
                            };
                            let ts = start.elapsed().as_millis() as u64;
                            if tx
                                .send(LiveEvent::Message {
                                    timestamp_ms: ts,
                                    wire_frames,
                                    was_fragmented,
                                    message,
                                })
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(err) => {
                            let _ = tx.send(LiveEvent::Disconnected(format!(
                                "message decode error: {err}"
                            )));
                            break;
                        }
                    },
                    Ok(None) => {}
                    Err(err) => {
                        let _ =
                            tx.send(LiveEvent::Disconnected(format!("reassembly error: {err}")));
                        break;
                    }
                }
            }
            Err(ProtocolError::Io(ref io_err))
                if io_err.kind() == ErrorKind::WouldBlock
                    || io_err.kind() == ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(ProtocolError::Io(ref io_err)) if io_err.kind() == ErrorKind::UnexpectedEof => {
                let _ = tx.send(LiveEvent::Disconnected("server closed socket".into()));
                break;
            }
            Err(err) => {
                let _ = tx.send(LiveEvent::Disconnected(format!("socket read error: {err}")));
                break;
            }
        }
    }
}
