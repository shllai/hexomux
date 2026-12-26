//! Reusable synchronous Wire Protocol v1 client library for `hexomuxd`.

pub mod attach;

use std::fmt::Write as _;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hexomux_proto::{
    connect_unix_stream, Capabilities, CellAttrs, CellContent, CellStyle, CellWidth, Color,
    CursorState, DirtyRow, ErrorCode, FramedConn, GridRow, Incarnation, KeyCode, KeyEventKind,
    Message, Modifiers, MouseButton, MouseEventKind, ProtocolError, ScreenKind, ScrollbackAnchor,
    ScrollbackPageFlags, SignalKind, SubscribeFlags, SubscriptionPriority, TerminalId,
    TerminalInfo, TerminalModes, TerminalRef, TerminalState, WaitStatus,
    DEFAULT_MAX_FRAME_PAYLOAD_LEN, MAX_TEXT_INPUT_LEN, PROTOCOL_VERSION_V1,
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

/// Decoded scrollback page returned by [`HexomuxClient::scrollback_get`].
#[derive(Debug, Clone)]
pub struct ScrollbackPageData {
    pub terminal_ref: TerminalRef,
    pub total_lines: u32,
    pub offset_from_bottom: u32,
    pub history_epoch: u64,
    pub earliest_line_id: u64,
    pub first_line_id: u64,
    pub truncated_lines: u64,
    pub flags: ScrollbackPageFlags,
    pub cols: u16,
    pub rows: Vec<GridRow>,
}

/// Captured atomic viewport state of a terminal returned by [`HexomuxClient::capture_terminal`].
#[derive(Debug, Clone)]
pub struct CapturedGrid {
    pub terminal_ref: TerminalRef,
    pub frame_seq: u64,
    pub cols: u16,
    pub rows: u16,
    pub screen: ScreenKind,
    pub cursor: CursorState,
    pub modes: TerminalModes,
    pub title: String,
    pub scrollback_lines: u32,
    pub rows_data: Vec<GridRow>,
}

impl CapturedGrid {
    pub fn row_text_trimmed(&self, row: &GridRow) -> String {
        let mut s = String::with_capacity(row.cells.len());
        for cell in &row.cells {
            if matches!(cell.width, CellWidth::SpacerTail | CellWidth::SpacerHead) {
                continue;
            }
            match &cell.content {
                CellContent::Empty => s.push(' '),
                CellContent::Char(ch) => s.push(*ch),
                CellContent::Grapheme(g) => s.push_str(g),
            }
        }
        s.trim_end_matches(' ').to_owned()
    }

    /// Plain-text viewport lines with trailing spaces trimmed per row.
    pub fn plain_lines(&self) -> Vec<String> {
        self.rows_data
            .iter()
            .map(|r| self.row_text_trimmed(r))
            .collect()
    }

    /// Plain-text viewport joined by `\n`, omitting trailing completely empty rows.
    pub fn plain_text(&self) -> String {
        let mut lines = self.plain_lines();
        while lines.last().is_some_and(String::is_empty) {
            lines.pop();
        }
        lines.join("\n")
    }

    /// ANSI-styled viewport text preserving SGR colors and attributes.
    pub fn ansi_text(&self) -> String {
        let mut out = String::with_capacity(usize::from(self.cols) * usize::from(self.rows));
        for (idx, row) in self.rows_data.iter().enumerate() {
            if idx > 0 {
                out.push('\n');
            }
            let mut cur_style = CellStyle::default();
            for cell in &row.cells {
                if matches!(cell.width, CellWidth::SpacerTail | CellWidth::SpacerHead) {
                    continue;
                }
                if cell.style != cur_style {
                    write_sgr_codes(&mut out, cell.style);
                    cur_style = cell.style;
                }
                match &cell.content {
                    CellContent::Empty => out.push(' '),
                    CellContent::Char(ch) => out.push(*ch),
                    CellContent::Grapheme(g) => out.push_str(g),
                }
            }
            if cur_style != CellStyle::default() {
                out.push_str("\x1b[0m");
            }
        }
        out
    }

    pub fn contains_text(&self, needle: &str) -> bool {
        self.plain_lines().iter().any(|line| line.contains(needle))
            || self.plain_text().contains(needle)
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_update(
        &mut self,
        terminal_ref: TerminalRef,
        base_seq: u64,
        frame_seq: u64,
        cols: u16,
        rows: u16,
        screen: ScreenKind,
        cursor: CursorState,
        modes: TerminalModes,
        title: Option<String>,
        scrollback_lines: u32,
        dirty_rows: Vec<DirtyRow>,
    ) -> bool {
        if terminal_ref != self.terminal_ref || base_seq != self.frame_seq {
            return false;
        }
        self.frame_seq = frame_seq;
        self.cols = cols;
        self.rows = rows;
        self.screen = screen;
        self.cursor = cursor;
        self.modes = modes;
        if let Some(t) = title {
            self.title = t;
        }
        self.scrollback_lines = scrollback_lines;
        for dr in dirty_rows {
            let idx = usize::from(dr.row_index);
            if idx < self.rows_data.len() {
                self.rows_data[idx] = dr.row;
            }
        }
        true
    }
}

/// Outcome of [`HexomuxClient::wait_for_text`].
#[derive(Debug, Clone)]
pub enum WaitTextOutcome {
    Matched(CapturedGrid),
    Exited {
        terminal_ref: TerminalRef,
        exit_code: Option<i32>,
        signal: Option<u32>,
    },
    TimedOut {
        terminal_ref: TerminalRef,
    },
}

pub(crate) fn write_sgr_codes(buf: &mut String, style: CellStyle) {
    buf.push_str("\x1b[0");
    let a = style.attrs.0;
    if (a & CellAttrs::BOLD) != 0 {
        buf.push_str(";1");
    }
    if (a & CellAttrs::FAINT) != 0 {
        buf.push_str(";2");
    }
    if (a & CellAttrs::ITALIC) != 0 {
        buf.push_str(";3");
    }
    if (a & CellAttrs::UNDERLINE_SINGLE) != 0 {
        buf.push_str(";4");
    } else if (a & CellAttrs::UNDERLINE_DOUBLE) != 0 {
        buf.push_str(";4:2");
    } else if (a & CellAttrs::UNDERLINE_CURLY) != 0 {
        buf.push_str(";4:3");
    } else if (a & CellAttrs::UNDERLINE_DOTTED) != 0 {
        buf.push_str(";4:4");
    } else if (a & CellAttrs::UNDERLINE_DASHED) != 0 {
        buf.push_str(";4:5");
    }
    if (a & CellAttrs::BLINK) != 0 {
        buf.push_str(";5");
    }
    if (a & CellAttrs::INVERSE) != 0 {
        buf.push_str(";7");
    }
    if (a & CellAttrs::INVISIBLE) != 0 {
        buf.push_str(";8");
    }
    if (a & CellAttrs::STRIKETHROUGH) != 0 {
        buf.push_str(";9");
    }
    if (a & CellAttrs::OVERLINE) != 0 {
        buf.push_str(";53");
    }
    match style.fg {
        Color::Default => {}
        Color::Indexed(i) => {
            let _ = write!(buf, ";38;5;{i}");
        }
        Color::Rgb(r, g, b) => {
            let _ = write!(buf, ";38;2;{r};{g};{b}");
        }
    }
    match style.bg {
        Color::Default => {}
        Color::Indexed(i) => {
            let _ = write!(buf, ";48;5;{i}");
        }
        Color::Rgb(r, g, b) => {
            let _ = write!(buf, ";48;2;{r};{g};{b}");
        }
    }
    match style.underline_color {
        Color::Default => {}
        Color::Indexed(i) => {
            let _ = write!(buf, ";58;5;{i}");
        }
        Color::Rgb(r, g, b) => {
            let _ = write!(buf, ";58;2;{r};{g};{b}");
        }
    }
    buf.push('m');
}

/// Parse a human-friendly key specification (e.g. `enter`, `esc`, `ctrl-c`, `alt-x`,
/// `shift-tab`, `ctrl-shift-up`, `f12`) into a Wire Protocol v1 `(KeyCode, Modifiers)` pair.
pub fn parse_key_spec(spec: &str) -> Result<(KeyCode, Modifiers), String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("empty key specification".into());
    }
    // Single literal character (e.g. `-`, `+`, `a`, `A`, `漢`)
    let mut chars = trimmed.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        return Ok((KeyCode::Char(ch), Modifiers::NONE));
    }

    let mut mods = 0u8;
    let mut parts: Vec<&str> = trimmed
        .split(['-', '+'])
        .filter(|s| !s.is_empty())
        .collect();
    // Handle trailing literal `-` or `+` like `ctrl--` or `ctrl-+`
    if trimmed.ends_with("--") {
        parts.push("-");
    } else if trimmed.ends_with("++") || trimmed.ends_with("-+") {
        parts.push("+");
    }
    if parts.is_empty() {
        return Err(format!("invalid key specification `{spec}`"));
    }

    let key_part = parts.pop().unwrap_or("");
    for m in parts {
        match m.to_ascii_lowercase().as_str() {
            "shift" | "s" => mods |= Modifiers::SHIFT,
            "alt" | "a" | "opt" | "option" => mods |= Modifiers::ALT,
            "ctrl" | "control" | "c" => mods |= Modifiers::CTRL,
            "super" | "cmd" | "win" => mods |= Modifiers::SUPER,
            "meta" | "m" => mods |= Modifiers::META,
            other => return Err(format!("unknown key modifier `{other}` in `{spec}`")),
        }
    }

    let lower = key_part.to_ascii_lowercase();
    let key = match lower.as_str() {
        "enter" | "return" | "cr" => KeyCode::Enter,
        "tab" => KeyCode::Tab,
        "backtab" | "btab" => {
            mods |= Modifiers::SHIFT;
            KeyCode::Tab
        }
        "backspace" | "bs" | "bspace" => KeyCode::Backspace,
        "escape" | "esc" => KeyCode::Escape,
        "space" | "spc" => KeyCode::Char(' '),
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "pageup" | "pgup" => KeyCode::PageUp,
        "pagedown" | "pgdn" | "pgdown" => KeyCode::PageDown,
        "insert" | "ins" => KeyCode::Insert,
        "delete" | "del" => KeyCode::Delete,
        "null" | "nul" => KeyCode::Null,
        other => {
            if let Some(num_str) = other.strip_prefix('f') {
                if let Ok(n) = num_str.parse::<u8>() {
                    if (1..=35).contains(&n) {
                        return Ok((KeyCode::F(n), Modifiers(mods)));
                    }
                }
            }
            let mut kc = key_part.chars();
            if let (Some(ch), None) = (kc.next(), kc.next()) {
                KeyCode::Char(ch)
            } else {
                return Err(format!("unknown key `{key_part}` in `{spec}`"));
            }
        }
    };

    Ok((key, Modifiers(mods)))
}

/// Parse a hex byte string (whitespace and optional `0x` prefixes allowed) into raw bytes.
pub fn parse_hex_bytes(raw: &str) -> Result<Vec<u8>, String> {
    let cleaned: String = raw
        .split_whitespace()
        .map(|tok| {
            tok.strip_prefix("0x")
                .or_else(|| tok.strip_prefix("0X"))
                .unwrap_or(tok)
        })
        .collect();
    if !cleaned.len().is_multiple_of(2) {
        return Err("hex string must contain an even number of hex digits".into());
    }
    let mut out = Vec::with_capacity(cleaned.len() / 2);
    for pair in cleaned.as_bytes().as_chunks::<2>().0 {
        let s = std::str::from_utf8(pair).map_err(|_| "invalid UTF-8 in hex string".to_string())?;
        let byte =
            u8::from_str_radix(s, 16).map_err(|_| format!("invalid hex byte `{s}` in `{raw}`"))?;
        out.push(byte);
    }
    Ok(out)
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

    pub fn subscribe_with_priority(
        &mut self,
        terminal_id: TerminalId,
        incarnation: Option<Incarnation>,
        priority: SubscriptionPriority,
        max_fps: u16,
        flags: SubscribeFlags,
    ) -> Result<(TerminalRef, SubscriptionPriority, u16), ClientError> {
        match self.request(&Message::Subscribe {
            terminal_id,
            incarnation,
            priority,
            max_fps,
            flags,
        })? {
            Message::SubscribeResponse {
                terminal_ref,
                priority: effective_priority,
                effective_max_fps,
            } => Ok((terminal_ref, effective_priority, effective_max_fps)),
            other => Err(ClientError::UnexpectedMessage(format!(
                "expected SUBSCRIBE_RESPONSE, got {:?}",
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
        let (tref, _prio, fps) =
            self.subscribe_with_priority(terminal_id, incarnation, priority, max_fps, flags)?;
        Ok((tref, fps))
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

    pub fn send_input_text(
        &mut self,
        terminal_ref: TerminalRef,
        text: String,
    ) -> Result<(), ClientError> {
        if text.len() > MAX_TEXT_INPUT_LEN {
            return Err(ClientError::Protocol(ProtocolError::LimitExceeded {
                field: "input.text",
                len: text.len(),
                max: MAX_TEXT_INPUT_LEN,
            }));
        }
        match self.request(&Message::InputText { terminal_ref, text })? {
            Message::Ok => Ok(()),
            other => Err(ClientError::UnexpectedMessage(format!(
                "expected OK, got {:?}",
                other.opcode()
            ))),
        }
    }

    pub fn send_input_key(
        &mut self,
        terminal_ref: TerminalRef,
        key: KeyCode,
        modifiers: Modifiers,
        event_kind: KeyEventKind,
    ) -> Result<(), ClientError> {
        match self.request(&Message::InputKey {
            terminal_ref,
            key,
            modifiers,
            event_kind,
        })? {
            Message::Ok => Ok(()),
            other => Err(ClientError::UnexpectedMessage(format!(
                "expected OK, got {:?}",
                other.opcode()
            ))),
        }
    }

    pub fn send_input_paste(
        &mut self,
        terminal_ref: TerminalRef,
        data: Vec<u8>,
    ) -> Result<(), ClientError> {
        let limit = self.welcome.max_paste_len as usize;
        if data.len() > limit {
            return Err(ClientError::Protocol(ProtocolError::LimitExceeded {
                field: "input.paste",
                len: data.len(),
                max: limit,
            }));
        }
        match self.request(&Message::InputPaste { terminal_ref, data })? {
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

    pub fn send_input_mouse(
        &mut self,
        terminal_ref: TerminalRef,
        kind: MouseEventKind,
        button: MouseButton,
        col: u16,
        row: u16,
        modifiers: Modifiers,
    ) -> Result<(), ClientError> {
        match self.request(&Message::InputMouse {
            terminal_ref,
            kind,
            button,
            col,
            row,
            modifiers,
        })? {
            Message::Ok => Ok(()),
            other => Err(ClientError::UnexpectedMessage(format!(
                "expected OK, got {:?}",
                other.opcode()
            ))),
        }
    }

    pub fn send_input_focus(
        &mut self,
        terminal_ref: TerminalRef,
        focused: bool,
    ) -> Result<(), ClientError> {
        match self.request(&Message::InputFocus {
            terminal_ref,
            focused,
        })? {
            Message::Ok => Ok(()),
            other => Err(ClientError::UnexpectedMessage(format!(
                "expected OK, got {:?}",
                other.opcode()
            ))),
        }
    }

    pub fn scrollback_get(
        &mut self,
        terminal_ref: TerminalRef,
        anchor: ScrollbackAnchor,
        limit: u16,
    ) -> Result<ScrollbackPageData, ClientError> {
        match self.request(&Message::ScrollbackGet {
            terminal_ref,
            anchor,
            limit,
        })? {
            Message::ScrollbackPage {
                terminal_ref,
                total_lines,
                offset_from_bottom,
                history_epoch,
                earliest_line_id,
                first_line_id,
                truncated_lines,
                flags,
                cols,
                rows,
            } => Ok(ScrollbackPageData {
                terminal_ref,
                total_lines,
                offset_from_bottom,
                history_epoch,
                earliest_line_id,
                first_line_id,
                truncated_lines,
                flags,
                cols,
                rows,
            }),
            other => Err(ClientError::UnexpectedMessage(format!(
                "expected SCROLLBACK_PAGE, got {:?}",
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

    /// Capture an atomic viewport snapshot of `terminal_id` strictly as a read-only observer,
    /// without disturbing any active interactive owner or terminal dimensions.
    pub fn capture_terminal(
        &mut self,
        terminal_id: TerminalId,
        incarnation: Option<Incarnation>,
    ) -> Result<CapturedGrid, ClientError> {
        let req_id = self.alloc_req_id();
        self.conn.send_message(
            req_id,
            &Message::Subscribe {
                terminal_id,
                incarnation,
                priority: SubscriptionPriority::High,
                max_fps: 60,
                flags: SubscribeFlags(
                    SubscribeFlags::REQUEST_INITIAL_SNAPSHOT | SubscribeFlags::READ_ONLY,
                ),
            },
        )?;

        let mut target_ref: Option<TerminalRef> = None;
        let mut captured: Option<CapturedGrid> = None;

        while target_ref.is_none() || captured.is_none() {
            let (resp_id, msg) = self.conn.recv_message()?;
            if resp_id == req_id {
                match msg {
                    Message::SubscribeResponse { terminal_ref, .. } => {
                        target_ref = Some(terminal_ref);
                    }
                    Message::Error {
                        code,
                        terminal_ref,
                        message,
                    } => {
                        return Err(ClientError::Server {
                            code,
                            terminal_ref,
                            message,
                        });
                    }
                    other => {
                        return Err(ClientError::UnexpectedMessage(format!(
                            "expected SUBSCRIBE_RESPONSE, got {:?}",
                            other.opcode()
                        )));
                    }
                }
            } else if resp_id == 0 {
                if let Message::GridSnapshot {
                    terminal_ref,
                    frame_seq,
                    cols,
                    rows,
                    screen,
                    cursor,
                    modes,
                    title,
                    scrollback_lines,
                    rows_data,
                } = msg
                {
                    if terminal_ref.terminal_id == terminal_id {
                        captured = Some(CapturedGrid {
                            terminal_ref,
                            frame_seq,
                            cols,
                            rows,
                            screen,
                            cursor,
                            modes,
                            title,
                            scrollback_lines,
                            rows_data,
                        });
                    }
                }
            }
        }

        let _ = self.unsubscribe(terminal_id);
        captured.ok_or_else(|| ClientError::UnexpectedMessage("missing initial snapshot".into()))
    }

    /// Observe `terminal_id` strictly as a read-only observer until its visible viewport contains
    /// `needle`, the terminal exits, or `timeout` elapses.
    pub fn wait_for_text(
        &mut self,
        terminal_id: TerminalId,
        incarnation: Option<Incarnation>,
        needle: &str,
        timeout: Option<Duration>,
    ) -> Result<WaitTextOutcome, ClientError> {
        let req_id = self.alloc_req_id();
        self.conn.send_message(
            req_id,
            &Message::Subscribe {
                terminal_id,
                incarnation,
                priority: SubscriptionPriority::High,
                max_fps: 60,
                flags: SubscribeFlags(
                    SubscribeFlags::REQUEST_INITIAL_SNAPSHOT | SubscribeFlags::READ_ONLY,
                ),
            },
        )?;

        let deadline = timeout.map(|t| Instant::now() + t);
        let mut target_ref: Option<TerminalRef> = None;
        let mut grid: Option<CapturedGrid> = None;

        // First receive SUBSCRIBE_RESPONSE (capturing any snapshot pushed around it).
        while target_ref.is_none() {
            let (resp_id, msg) = self.conn.recv_message()?;
            if resp_id == req_id {
                match msg {
                    Message::SubscribeResponse { terminal_ref, .. } => {
                        target_ref = Some(terminal_ref);
                    }
                    Message::Error {
                        code,
                        terminal_ref,
                        message,
                    } => {
                        return Err(ClientError::Server {
                            code,
                            terminal_ref,
                            message,
                        });
                    }
                    other => {
                        return Err(ClientError::UnexpectedMessage(format!(
                            "expected SUBSCRIBE_RESPONSE, got {:?}",
                            other.opcode()
                        )));
                    }
                }
            } else if resp_id == 0 {
                if let Message::GridSnapshot {
                    terminal_ref,
                    frame_seq,
                    cols,
                    rows,
                    screen,
                    cursor,
                    modes,
                    title,
                    scrollback_lines,
                    rows_data,
                } = msg
                {
                    if terminal_ref.terminal_id == terminal_id {
                        grid = Some(CapturedGrid {
                            terminal_ref,
                            frame_seq,
                            cols,
                            rows,
                            screen,
                            cursor,
                            modes,
                            title,
                            scrollback_lines,
                            rows_data,
                        });
                    }
                }
            }
        }

        let tref = target_ref.unwrap_or(TerminalRef::new(terminal_id.0, 1));
        if let Some(ref g) = grid {
            if g.contains_text(needle) {
                let _ = self.unsubscribe(terminal_id);
                return Ok(WaitTextOutcome::Matched(g.clone()));
            }
        }

        self.set_read_timeout(Some(Duration::from_millis(50)))?;
        loop {
            if let Some(dl) = deadline {
                if Instant::now() >= dl {
                    let _ = self.set_read_timeout(Some(Duration::from_secs(5)));
                    let _ = self.unsubscribe(terminal_id);
                    return Ok(WaitTextOutcome::TimedOut { terminal_ref: tref });
                }
            }

            match self.conn.recv_message() {
                Ok((0, msg)) => match msg {
                    Message::GridSnapshot {
                        terminal_ref,
                        frame_seq,
                        cols,
                        rows,
                        screen,
                        cursor,
                        modes,
                        title,
                        scrollback_lines,
                        rows_data,
                    } if terminal_ref == tref => {
                        let g = CapturedGrid {
                            terminal_ref,
                            frame_seq,
                            cols,
                            rows,
                            screen,
                            cursor,
                            modes,
                            title,
                            scrollback_lines,
                            rows_data,
                        };
                        if g.contains_text(needle) {
                            let _ = self.set_read_timeout(Some(Duration::from_secs(5)));
                            let _ = self.unsubscribe(terminal_id);
                            return Ok(WaitTextOutcome::Matched(g));
                        }
                        grid = Some(g);
                    }
                    Message::GridUpdate {
                        terminal_ref,
                        base_seq,
                        frame_seq,
                        cols,
                        rows,
                        screen,
                        cursor,
                        modes,
                        title,
                        scrollback_lines,
                        dirty_rows,
                    } if terminal_ref == tref => {
                        if let Some(ref mut g) = grid {
                            let ok = g.apply_update(
                                terminal_ref,
                                base_seq,
                                frame_seq,
                                cols,
                                rows,
                                screen,
                                cursor,
                                modes,
                                title,
                                scrollback_lines,
                                dirty_rows,
                            );
                            if !ok {
                                let resync_id = self.alloc_req_id();
                                let _ = self.conn.send_message(
                                    resync_id,
                                    &Message::Resync {
                                        terminal_ref: tref,
                                        last_seen_seq: g.frame_seq,
                                    },
                                );
                            } else if g.contains_text(needle) {
                                let _ = self.set_read_timeout(Some(Duration::from_secs(5)));
                                let _ = self.unsubscribe(terminal_id);
                                return Ok(WaitTextOutcome::Matched(g.clone()));
                            }
                        }
                    }
                    Message::TerminalStateChanged {
                        terminal_ref,
                        state: TerminalState::Exited { exit_code, signal },
                    } if terminal_ref == tref => {
                        let _ = self.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = self.unsubscribe(terminal_id);
                        return Ok(WaitTextOutcome::Exited {
                            terminal_ref: tref,
                            exit_code,
                            signal,
                        });
                    }
                    _ => {}
                },
                Ok(_) => {}
                Err(ProtocolError::Io(ref err))
                    if matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(err) => {
                    return Err(ClientError::Protocol(err));
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn parse_key_spec_covers_special_keys_and_modifiers() {
        assert_eq!(
            parse_key_spec("Enter").unwrap(),
            (KeyCode::Enter, Modifiers::NONE)
        );
        assert_eq!(
            parse_key_spec("esc").unwrap(),
            (KeyCode::Escape, Modifiers::NONE)
        );
        assert_eq!(
            parse_key_spec("ctrl-c").unwrap(),
            (KeyCode::Char('c'), Modifiers(Modifiers::CTRL))
        );
        assert_eq!(
            parse_key_spec("alt-x").unwrap(),
            (KeyCode::Char('x'), Modifiers(Modifiers::ALT))
        );
        assert_eq!(
            parse_key_spec("ctrl-shift-up").unwrap(),
            (KeyCode::Up, Modifiers(Modifiers::CTRL | Modifiers::SHIFT))
        );
        assert_eq!(
            parse_key_spec("shift-tab").unwrap(),
            (KeyCode::Tab, Modifiers(Modifiers::SHIFT))
        );
        assert_eq!(
            parse_key_spec("backtab").unwrap(),
            (KeyCode::Tab, Modifiers(Modifiers::SHIFT))
        );
        assert_eq!(
            parse_key_spec("F12").unwrap(),
            (KeyCode::F(12), Modifiers::NONE)
        );
        assert_eq!(
            parse_key_spec("space").unwrap(),
            (KeyCode::Char(' '), Modifiers::NONE)
        );
        assert!(parse_key_spec("unknown-key-xyz").is_err());
    }

    #[test]
    fn parse_hex_bytes_handles_spaces_and_prefixes() {
        assert_eq!(parse_hex_bytes("1b 5b 41").unwrap(), vec![0x1b, 0x5b, 0x41]);
        assert_eq!(parse_hex_bytes("0x03 0x04").unwrap(), vec![0x03, 0x04]);
        assert!(parse_hex_bytes("abc").is_err());
    }
}
