//! Reusable synchronous Wire Protocol v1 client library for `hexomuxd`.

pub mod attach;

use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hexomux_proto::{
    connect_unix_stream, Capabilities, ErrorCode, FramedConn, Incarnation, Message, ProtocolError,
    SignalKind, SubscribeFlags, SubscriptionPriority, TerminalId, TerminalInfo, TerminalRef,
    WaitStatus, DEFAULT_MAX_FRAME_PAYLOAD_LEN, PROTOCOL_VERSION_V1,
};

/// Result of the `HELLO` / `WELCOME` handshake.
#[derive(Debug, Clone)]
pub struct WelcomeInfo {
    pub negotiated_version: u16,
    pub server_capabilities: Capabilities,
    pub negotiated_capabilities: Capabilities,
    pub max_frame_payload_len: u32,
    pub max_paste_len: u32,
    pub server_name: String,
    pub server_instance_id: u64,
}

/// High-level synchronous Wire Protocol v1 client error.
#[derive(Debug)]
pub enum ClientError {
    Protocol(ProtocolError),
    Server {
        code: ErrorCode,
        terminal_ref: Option<TerminalRef>,
        message: String,
    },
    UnexpectedMessage(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Protocol(err) => write!(f, "{err}"),
            Self::Server {
                code,
                terminal_ref,
                message,
            } => {
                if let Some(tref) = terminal_ref {
                    write!(
                        f,
                        "server error {code:?} (terminal {}:{}): {message}",
                        tref.terminal_id.0, tref.incarnation.0
                    )
                } else {
                    write!(f, "server error {code:?}: {message}")
                }
            }
            Self::UnexpectedMessage(detail) => write!(f, "unexpected server message: {detail}"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<ProtocolError> for ClientError {
    fn from(value: ProtocolError) -> Self {
        Self::Protocol(value)
    }
}

/// Synchronous Wire Protocol v1 client over a local Unix domain socket.
pub struct HexomuxClient {
    conn: FramedConn<UnixStream>,
    welcome: WelcomeInfo,
    next_req_id: u32,
}

impl HexomuxClient {
    pub fn connect(socket_path: &Path, client_name: &str) -> Result<Self, ClientError> {
        Self::connect_with_options(
            socket_path,
            client_name,
            Capabilities::ALL_V1,
            DEFAULT_MAX_FRAME_PAYLOAD_LEN,
        )
    }

    pub fn connect_with_options(
        socket_path: &Path,
        client_name: &str,
        capabilities: Capabilities,
        max_frame_payload_len: u32,
    ) -> Result<Self, ClientError> {
        let stream = connect_unix_stream(socket_path)?;
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .map_err(ProtocolError::Io)?;
        stream
            .set_write_timeout(Some(Duration::from_secs(10)))
            .map_err(ProtocolError::Io)?;

        let mut conn = FramedConn::new(stream);
        conn.set_max_frame_payload(max_frame_payload_len);

        let req_id = 1u32;
        conn.send_message(
            req_id,
            &Message::Hello {
                client_min_version: PROTOCOL_VERSION_V1,
                client_max_version: PROTOCOL_VERSION_V1,
                capabilities,
                max_frame_payload_len,
                client_name: client_name.to_owned(),
            },
        )?;

        let (_, msg) = conn.recv_message()?;
        match msg {
            Message::Welcome {
                negotiated_version,
                server_capabilities,
                negotiated_capabilities,
                max_frame_payload_len: negotiated_max,
                max_paste_len,
                server_name,
                server_instance_id,
            } => {
                conn.set_max_frame_payload(negotiated_max);
                Ok(Self {
                    conn,
                    welcome: WelcomeInfo {
                        negotiated_version,
                        server_capabilities,
                        negotiated_capabilities,
                        max_frame_payload_len: negotiated_max,
                        max_paste_len,
                        server_name,
                        server_instance_id,
                    },
                    next_req_id: 2,
                })
            }
            Message::Error {
                code,
                terminal_ref,
                message,
            } => Err(ClientError::Server {
                code,
                terminal_ref,
                message,
            }),
            other => Err(ClientError::UnexpectedMessage(format!(
                "expected WELCOME, got {:?}",
                other.opcode()
            ))),
        }
    }

    pub fn welcome(&self) -> &WelcomeInfo {
        &self.welcome
    }

    pub fn into_conn(self) -> FramedConn<UnixStream> {
        self.conn
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> Result<(), ClientError> {
        self.conn
            .stream()
            .set_read_timeout(timeout)
            .map_err(|e| ClientError::Protocol(ProtocolError::Io(e)))
    }

    fn alloc_req_id(&mut self) -> u32 {
        let id = self.next_req_id;
        self.next_req_id = self.next_req_id.wrapping_add(1).max(1);
        id
    }

    /// Send a request and wait for its correlated response (`request_id`), skipping push frames.
    pub fn request(&mut self, msg: &Message) -> Result<Message, ClientError> {
        let req_id = self.alloc_req_id();
        self.conn.send_message(req_id, msg)?;
        loop {
            let (resp_id, resp) = self.conn.recv_message()?;
            if resp_id == 0 {
                // Skip asynchronous push messages while waiting for an RPC response.
                continue;
            }
            if resp_id != req_id {
                continue;
            }
            if let Message::Error {
                code,
                terminal_ref,
                message,
            } = resp
            {
                return Err(ClientError::Server {
                    code,
                    terminal_ref,
                    message,
                });
            }
            return Ok(resp);
        }
    }

    pub fn ping(&mut self) -> Result<Duration, ClientError> {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(1);
        let t0 = Instant::now();
        let resp = self.request(&Message::Ping {
            nonce,
            timestamp_us: 0,
        })?;
        match resp {
            Message::Pong { nonce: got, .. } if got == nonce => Ok(t0.elapsed()),
            other => Err(ClientError::UnexpectedMessage(format!(
                "expected PONG, got {:?}",
                other.opcode()
            ))),
        }
    }

    pub fn create_terminal(
        &mut self,
        cols: u16,
        rows: u16,
        argv: Vec<String>,
        cwd: Option<String>,
        env: Vec<(String, String)>,
    ) -> Result<TerminalInfo, ClientError> {
        match self.request(&Message::TerminalCreate {
            cols,
            rows,
            argv,
            cwd,
            env,
        })? {
            Message::TerminalCreateResponse { info } => Ok(info),
            other => Err(ClientError::UnexpectedMessage(format!(
                "expected TERMINAL_CREATE_RESPONSE, got {:?}",
                other.opcode()
            ))),
        }
    }

    pub fn list_terminals(&mut self) -> Result<Vec<TerminalInfo>, ClientError> {
        match self.request(&Message::TerminalList)? {
            Message::TerminalListResponse { terminals } => Ok(terminals),
            other => Err(ClientError::UnexpectedMessage(format!(
                "expected TERMINAL_LIST_RESPONSE, got {:?}",
                other.opcode()
            ))),
        }
    }

    pub fn resolve_ref(
        &mut self,
        terminal_id: TerminalId,
        incarnation: Option<Incarnation>,
    ) -> Result<TerminalRef, ClientError> {
        if let Some(inc) = incarnation {
            return Ok(TerminalRef {
                terminal_id,
                incarnation: inc,
            });
        }
        let list = self.list_terminals()?;
        list.into_iter()
            .find(|info| info.terminal_ref.terminal_id == terminal_id)
            .map(|info| info.terminal_ref)
            .ok_or_else(|| ClientError::Server {
                code: ErrorCode::TerminalNotFound,
                terminal_ref: None,
                message: format!("terminal {} not found", terminal_id.0),
            })
    }

    pub fn signal_terminal(
        &mut self,
        terminal_ref: TerminalRef,
        signal: SignalKind,
    ) -> Result<(), ClientError> {
        match self.request(&Message::TerminalSignal {
            terminal_ref,
            signal,
        })? {
            Message::Ok => Ok(()),
            other => Err(ClientError::UnexpectedMessage(format!(
                "expected OK, got {:?}",
                other.opcode()
            ))),
        }
    }

    pub fn wait_terminal(
        &mut self,
        terminal_ref: TerminalRef,
        timeout_ms: u32,
    ) -> Result<WaitStatus, ClientError> {
        if timeout_ms == u32::MAX {
            self.set_read_timeout(None)?;
        } else {
            let secs = (u64::from(timeout_ms) / 1000).saturating_add(10);
            self.set_read_timeout(Some(Duration::from_secs(secs)))?;
        }
        match self.request(&Message::TerminalWait {
            terminal_ref,
            timeout_ms,
        })? {
            Message::TerminalWaitResponse { status, .. } => Ok(status),
            other => Err(ClientError::UnexpectedMessage(format!(
                "expected TERMINAL_WAIT_RESPONSE, got {:?}",
                other.opcode()
            ))),
        }
    }

    pub fn respawn_terminal(
        &mut self,
        terminal_ref: TerminalRef,
        argv: Vec<String>,
        cwd: Option<String>,
        env: Vec<(String, String)>,
    ) -> Result<TerminalInfo, ClientError> {
        match self.request(&Message::TerminalRespawn {
            terminal_ref,
            argv,
            cwd,
            env,
        })? {
            Message::TerminalRespawnResponse { info } => Ok(info),
            other => Err(ClientError::UnexpectedMessage(format!(
                "expected TERMINAL_RESPAWN_RESPONSE, got {:?}",
                other.opcode()
            ))),
        }
    }

    pub fn close_terminal(
        &mut self,
        terminal_ref: TerminalRef,
        force: bool,
    ) -> Result<(), ClientError> {
        match self.request(&Message::TerminalClose {
            terminal_ref,
            force,
        })? {
            Message::Ok => Ok(()),
            other => Err(ClientError::UnexpectedMessage(format!(
                "expected OK, got {:?}",
                other.opcode()
            ))),
        }
    }

    pub fn subscribe(
        &mut self,
        terminal_id: TerminalId,
        incarnation: Option<Incarnation>,
        priority: SubscriptionPriority,
        max_fps: u16,
        flags: SubscribeFlags,
    ) -> Result<(TerminalRef, u16), ClientError> {
        match self.request(&Message::Subscribe {
            terminal_id,
            incarnation,
            priority,
            max_fps,
            flags,
        })? {
            Message::SubscribeResponse {
                terminal_ref,
                effective_max_fps,
                ..
            } => Ok((terminal_ref, effective_max_fps)),
            other => Err(ClientError::UnexpectedMessage(format!(
                "expected SUBSCRIBE_RESPONSE, got {:?}",
                other.opcode()
            ))),
        }
    }

    pub fn unsubscribe(&mut self, terminal_id: TerminalId) -> Result<(), ClientError> {
        match self.request(&Message::Unsubscribe { terminal_id })? {
            Message::Ok => Ok(()),
            other => Err(ClientError::UnexpectedMessage(format!(
                "expected OK, got {:?}",
                other.opcode()
            ))),
        }
    }

    pub fn resync(
        &mut self,
        terminal_ref: TerminalRef,
        last_seen_seq: u64,
    ) -> Result<(), ClientError> {
        match self.request(&Message::Resync {
            terminal_ref,
            last_seen_seq,
        })? {
            Message::Ok => Ok(()),
            other => Err(ClientError::UnexpectedMessage(format!(
                "expected OK, got {:?}",
                other.opcode()
            ))),
        }
    }

    pub fn send_input_raw(
        &mut self,
        terminal_ref: TerminalRef,
        bytes: Vec<u8>,
    ) -> Result<(), ClientError> {
        match self.request(&Message::InputRaw {
            terminal_ref,
            bytes,
        })? {
            Message::Ok => Ok(()),
            other => Err(ClientError::UnexpectedMessage(format!(
                "expected OK, got {:?}",
                other.opcode()
            ))),
        }
    }

    pub fn resize(
        &mut self,
        terminal_ref: TerminalRef,
        cols: u16,
        rows: u16,
    ) -> Result<(), ClientError> {
        match self.request(&Message::Resize {
            terminal_ref,
            cols,
            rows,
            cell_width_px: 0,
            cell_height_px: 0,
        })? {
            Message::Ok => Ok(()),
            other => Err(ClientError::UnexpectedMessage(format!(
                "expected OK, got {:?}",
                other.opcode()
            ))),
        }
    }
}
