use std::fs::{self, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use hexomux_proto::{
    CellContent, CellStyle, CellWidth, CursorShape, CursorState, ErrorCode, FramedConn, GridRow,
    Incarnation, Message, ProtocolError, SubscribeFlags, SubscriptionPriority, TerminalId,
    TerminalRef, TerminalState,
};
use rustix::process::{kill_process, Pid, Signal};
use rustix::termios::{self, OptionalActions, Termios};

use crate::{write_sgr_codes, ClientError, HexomuxClient};

/// Options controlling `hexomux attach`.
#[derive(Debug, Clone)]
pub struct AttachOptions {
    pub terminal_id: TerminalId,
    pub incarnation: Option<Incarnation>,
    pub detach_byte: Option<u8>,
    pub read_only: bool,
    pub no_resize: bool,
    pub max_fps: u16,
    pub max_frames: Option<u64>,
}

/// Parse human-readable detach key specs like `ctrl-]`, `^]`, `ctrl-b`, `none`.
pub fn parse_detach_key(spec: &str) -> Result<Option<u8>, String> {
    let lower = spec.trim().to_ascii_lowercase();
    if lower == "none" || lower == "off" || lower.is_empty() {
        return Ok(None);
    }
    if lower == "ctrl-]" || lower == "^]" {
        return Ok(Some(0x1d));
    }
    if let Some(ch) = lower
        .strip_prefix("ctrl-")
        .or_else(|| lower.strip_prefix('^'))
    {
        let mut chars = ch.chars();
        if let (Some(c), None) = (chars.next(), chars.next()) {
            if c.is_ascii_alphabetic() {
                let code = (c.to_ascii_lowercase() as u8) - b'a' + 1;
                return Ok(Some(code));
            }
        }
    }
    Err(format!(
        "invalid detach key `{spec}` (expected e.g. `ctrl-]`, `ctrl-b`, or `none`)"
    ))
}

fn attached_dir_for_socket(socket_path: &Path) -> PathBuf {
    let parent = socket_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("/tmp"));
    parent.join("attached")
}

struct AttachPidGuard {
    path: PathBuf,
}

impl AttachPidGuard {
    fn register(socket_path: &Path, terminal_id: TerminalId) -> io::Result<Self> {
        let dir = attached_dir_for_socket(socket_path);
        if !dir.exists() {
            fs::create_dir_all(&dir)?;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        }
        let pid = std::process::id();
        let path = dir.join(format!("{}.{pid}", terminal_id.0));
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)?;
        writeln!(f, "{pid}")?;
        Ok(Self { path })
    }
}

impl Drop for AttachPidGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

struct RawModeGuard {
    orig: Termios,
}

impl RawModeGuard {
    fn enter() -> io::Result<Self> {
        let stdin = io::stdin();
        let orig = termios::tcgetattr(&stdin).map_err(io::Error::from)?;
        let mut raw = orig.clone();
        raw.make_raw();
        termios::tcsetattr(&stdin, OptionalActions::Now, &raw).map_err(io::Error::from)?;

        let mut stdout = io::stdout();
        let _ = stdout.write_all(b"\x1b[?1049h\x1b[?2004h\x1b[?25l\x1b[2J\x1b[H");
        let _ = stdout.flush();
        Ok(Self { orig })
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let mut stdout = io::stdout();
        let _ = stdout.write_all(b"\x1b[0m\x1b[?2004l\x1b[?25h\x1b[?1049l");
        let _ = stdout.flush();
        let stdin = io::stdin();
        let _ = termios::tcsetattr(&stdin, OptionalActions::Now, &self.orig);
    }
}

/// Signal any local `hexomux attach` processes attached to `terminal_id` to cleanly unsubscribe
/// and exit without disturbing the running terminal in `hexomuxd`.
pub fn detach_local_clients(socket_path: &Path, terminal_id: TerminalId) -> io::Result<usize> {
    let dir = attached_dir_for_socket(socket_path);
    let prefix = format!("{}.", terminal_id.0);
    let mut detached = 0usize;

    let entries = match fs::read_dir(&dir) {
        Ok(e) => e,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err),
    };

    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(pid_str) = name_str.strip_prefix(&prefix) else {
            continue;
        };
        let Ok(raw_pid) = pid_str.parse::<i32>() else {
            let _ = fs::remove_file(entry.path());
            continue;
        };
        if let Some(pid) = Pid::from_raw(raw_pid) {
            match kill_process(pid, Signal::USR1) {
                Ok(()) => detached += 1,
                Err(_) => {
                    // Stale attach pidfile
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }
    Ok(detached)
}

/// Attach to a live terminal, rendering `GRID_SNAPSHOT`/`GRID_UPDATE` frames and forwarding input,
/// detaching cleanly on detach key, `SIGUSR1` (`hexomux detach`), `SIGTERM`, or `SIGHUP`.
pub fn run_attach(socket_path: &Path, opts: AttachOptions) -> Result<(), ClientError> {
    let mut client = HexomuxClient::connect(socket_path, "hexomux-cli-attach")?;
    let sub_flags = if opts.read_only {
        SubscribeFlags(SubscribeFlags::REQUEST_INITIAL_SNAPSHOT | SubscribeFlags::READ_ONLY)
    } else {
        SubscribeFlags(SubscribeFlags::REQUEST_INITIAL_SNAPSHOT)
    };
    let (tref, granted_priority, _fps) = client.subscribe_with_priority(
        opts.terminal_id,
        opts.incarnation,
        SubscriptionPriority::High,
        opts.max_fps,
        sub_flags,
    )?;

    if !opts.read_only && granted_priority != SubscriptionPriority::High {
        let _ = client.unsubscribe(tref.terminal_id);
        return Err(ClientError::Server {
            code: ErrorCode::ReadOnly,
            terminal_ref: Some(tref),
            message: format!(
                "terminal {} already has an active interactive owner (use --read-only to observe)",
                tref.terminal_id.0
            ),
        });
    }

    let is_tty = io::stdin().is_terminal() && io::stdout().is_terminal();
    let _pid_guard = AttachPidGuard::register(socket_path, tref.terminal_id).ok();
    let _raw_guard = if is_tty {
        RawModeGuard::enter().ok()
    } else {
        None
    };

    // Match remote PTY size to local TTY only if attached as active interactive owner
    if is_tty && !opts.read_only && !opts.no_resize {
        if let Ok(ws) = termios::tcgetwinsize(io::stdout()) {
            if ws.ws_col > 0 && ws.ws_row > 0 {
                let _ = client.resize(tref, ws.ws_col, ws.ws_row);
            }
        }
    }

    let max_frame = client.welcome().max_frame_payload_len;
    let max_paste = client.welcome().max_paste_len as usize;
    let conn = client.into_conn();
    let stream = conn.into_inner();
    let write_stream = stream
        .try_clone()
        .map_err(|e| ClientError::Protocol(ProtocolError::Io(e)))?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));

    let stop = Arc::new(AtomicBool::new(false));
    let resize_flag = Arc::new(AtomicBool::new(false));
    let shared_ref = Arc::new(std::sync::Mutex::new(tref));

    // Background signal watcher (SIGUSR1 = detach, SIGTERM/SIGHUP = detach, SIGWINCH = resize)
    let sig_stop = Arc::clone(&stop);
    let sig_resize = Arc::clone(&resize_flag);
    std::thread::spawn(move || {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        rt.block_on(async move {
            let mut usr1 =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::user_defined1()).ok();
            let mut term =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
            let mut hup =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()).ok();
            let mut winch =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change()).ok();
            loop {
                if sig_stop.load(Ordering::Relaxed) {
                    break;
                }
                tokio::select! {
                    _ = async {
                        if let Some(ref mut s) = usr1 { s.recv().await; } else { std::future::pending::<()>().await; }
                    } => {
                        sig_stop.store(true, Ordering::SeqCst);
                        break;
                    }
                    _ = async {
                        if let Some(ref mut s) = term { s.recv().await; } else { std::future::pending::<()>().await; }
                    } => {
                        sig_stop.store(true, Ordering::SeqCst);
                        break;
                    }
                    _ = async {
                        if let Some(ref mut s) = hup { s.recv().await; } else { std::future::pending::<()>().await; }
                    } => {
                        sig_stop.store(true, Ordering::SeqCst);
                        break;
                    }
                    _ = async {
                        if let Some(ref mut s) = winch { s.recv().await; } else { std::future::pending::<()>().await; }
                    } => {
                        sig_resize.store(true, Ordering::SeqCst);
                    }
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                }
            }
        });
    });

    // Shared writer guarded by Mutex for stdin input, resize, and final UNSUBSCRIBE
    let mut writer_conn = FramedConn::new(write_stream);
    writer_conn.set_max_frame_payload(max_frame);
    let writer = Arc::new(std::sync::Mutex::new((writer_conn, 100u32)));

    // Spawn stdin reader thread:
    // - Interactive owner: forwards keystrokes & bounded bracketed pastes, detaches on detach_byte
    // - Read-only TTY observer: listens ONLY for detach_byte, never forwards any input
    if !opts.read_only || (is_tty && opts.detach_byte.is_some()) {
        let in_stop = Arc::clone(&stop);
        let in_writer = Arc::clone(&writer);
        let in_ref = Arc::clone(&shared_ref);
        let detach_byte = opts.detach_byte;
        let read_only = opts.read_only;
        std::thread::spawn(move || {
            let mut stdin = io::stdin();
            let mut buf = [0u8; 4096];
            let mut parser = StdinPasteParser::new(max_paste);
            while !in_stop.load(Ordering::Relaxed) {
                match stdin.read(&mut buf) {
                    Ok(0) => {
                        // EOF on stdin (e.g. /dev/null in headless mode): stop reading stdin, stay attached until detached!
                        break;
                    }
                    Ok(n) => {
                        let slice = &buf[..n];
                        if read_only {
                            if let Some(db) = detach_byte {
                                if slice.contains(&db) {
                                    in_stop.store(true, Ordering::SeqCst);
                                    break;
                                }
                            }
                            continue;
                        }

                        let cur_ref = *in_ref.lock().unwrap_or_else(|e| e.into_inner());
                        for event in parser.feed(slice, detach_byte) {
                            match event {
                                StdinEvent::Raw(bytes) => {
                                    if !bytes.is_empty() {
                                        send_input(&in_writer, cur_ref, bytes);
                                    }
                                }
                                StdinEvent::Paste(data) => {
                                    if !data.is_empty() {
                                        send_paste(&in_writer, cur_ref, data);
                                    }
                                }
                                StdinEvent::Detach => {
                                    in_stop.store(true, Ordering::SeqCst);
                                    return;
                                }
                            }
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });
    }

    // Main render loop reading frames from daemon
    let mut reader_conn = FramedConn::new(stream);
    reader_conn.set_max_frame_payload(max_frame);
    let mut stdout = io::stdout();
    let mut render_buf = String::with_capacity(16 * 1024);
    let mut frames_received = 0u64;
    let mut current_ref = tref;
    let mut last_seq = 0u64;

    while !stop.load(Ordering::Relaxed) {
        if is_tty && !opts.read_only && !opts.no_resize && resize_flag.swap(false, Ordering::SeqCst)
        {
            if let Ok(ws) = termios::tcgetwinsize(io::stdout()) {
                if ws.ws_col > 0 && ws.ws_row > 0 {
                    send_resize(&writer, current_ref, ws.ws_col, ws.ws_row);
                }
            }
        }

        match reader_conn.recv_message() {
            Ok((_req_id, msg)) => match msg {
                Message::GridSnapshot {
                    terminal_ref,
                    frame_seq,
                    rows_data,
                    cursor,
                    ..
                } => {
                    current_ref = terminal_ref;
                    *shared_ref.lock().unwrap_or_else(|e| e.into_inner()) = terminal_ref;
                    last_seq = frame_seq;
                    frames_received += 1;
                    if is_tty {
                        render_snapshot(&mut render_buf, &rows_data, cursor);
                        let _ = stdout.write_all(render_buf.as_bytes());
                        let _ = stdout.flush();
                    }
                    if let Some(limit) = opts.max_frames {
                        if frames_received >= limit {
                            stop.store(true, Ordering::SeqCst);
                            break;
                        }
                    }
                }
                Message::GridUpdate {
                    terminal_ref,
                    base_seq,
                    frame_seq,
                    dirty_rows,
                    cursor,
                    ..
                } => {
                    current_ref = terminal_ref;
                    *shared_ref.lock().unwrap_or_else(|e| e.into_inner()) = terminal_ref;
                    if last_seq != 0 && base_seq != last_seq {
                        send_resync(&writer, current_ref, last_seq);
                        continue;
                    }
                    last_seq = frame_seq;
                    frames_received += 1;
                    if is_tty {
                        render_update(&mut render_buf, &dirty_rows, cursor);
                        let _ = stdout.write_all(render_buf.as_bytes());
                        let _ = stdout.flush();
                    }
                    if let Some(limit) = opts.max_frames {
                        if frames_received >= limit {
                            stop.store(true, Ordering::SeqCst);
                            break;
                        }
                    }
                }
                Message::TerminalStateChanged {
                    terminal_ref,
                    state: TerminalState::Exited { .. },
                } if terminal_ref == current_ref => {
                    stop.store(true, Ordering::SeqCst);
                    break;
                }
                _ => {}
            },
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
            Err(_) => {
                break;
            }
        }
    }

    // Cleanly unsubscribe on detach so the daemon keeps the terminal alive!
    if let Ok(mut guard) = writer.lock() {
        let req_id = guard.1;
        guard.1 = guard.1.wrapping_add(1).max(1);
        let _ = guard.0.send_message(
            req_id,
            &Message::Unsubscribe {
                terminal_id: current_ref.terminal_id,
            },
        );
    }

    Ok(())
}

enum StdinEvent {
    Raw(Vec<u8>),
    Paste(Vec<u8>),
    Detach,
}

const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";

struct StdinPasteParser {
    in_paste: bool,
    pending: Vec<u8>,
    paste_buf: Vec<u8>,
    paste_overflow: bool,
    max_paste: usize,
}

impl StdinPasteParser {
    fn new(max_paste: usize) -> Self {
        Self {
            in_paste: false,
            pending: Vec::new(),
            paste_buf: Vec::new(),
            paste_overflow: false,
            max_paste,
        }
    }

    fn feed(&mut self, bytes: &[u8], detach_byte: Option<u8>) -> Vec<StdinEvent> {
        self.pending.extend_from_slice(bytes);
        let mut out = Vec::new();

        loop {
            if !self.in_paste {
                if let Some(pos) = find_subslice(&self.pending, PASTE_START) {
                    let before: Vec<u8> = self.pending.drain(..pos).collect();
                    self.pending.drain(..PASTE_START.len());
                    if emit_raw_checking_detach(&before, detach_byte, &mut out) {
                        return out;
                    }
                    self.in_paste = true;
                    self.paste_buf.clear();
                    self.paste_overflow = false;
                    continue;
                }
                let keep = partial_suffix_len(&self.pending, PASTE_START);
                let flush_len = self.pending.len().saturating_sub(keep);
                if flush_len > 0 {
                    let chunk: Vec<u8> = self.pending.drain(..flush_len).collect();
                    if emit_raw_checking_detach(&chunk, detach_byte, &mut out) {
                        return out;
                    }
                }
                break;
            } else {
                if let Some(pos) = find_subslice(&self.pending, PASTE_END) {
                    let chunk: Vec<u8> = self.pending.drain(..pos).collect();
                    self.pending.drain(..PASTE_END.len());
                    self.append_paste_bounded(&chunk);
                    if !self.paste_overflow {
                        out.push(StdinEvent::Paste(std::mem::take(&mut self.paste_buf)));
                    } else {
                        self.paste_buf.clear();
                    }
                    self.in_paste = false;
                    self.paste_overflow = false;
                    continue;
                }
                let keep = partial_suffix_len(&self.pending, PASTE_END);
                let flush_len = self.pending.len().saturating_sub(keep);
                if flush_len > 0 {
                    let chunk: Vec<u8> = self.pending.drain(..flush_len).collect();
                    self.append_paste_bounded(&chunk);
                }
                break;
            }
        }

        out
    }

    fn append_paste_bounded(&mut self, chunk: &[u8]) {
        if self.paste_overflow {
            return;
        }
        if self.paste_buf.len().saturating_add(chunk.len()) > self.max_paste {
            self.paste_overflow = true;
            self.paste_buf.clear();
            return;
        }
        self.paste_buf.extend_from_slice(chunk);
    }
}

fn emit_raw_checking_detach(
    chunk: &[u8],
    detach_byte: Option<u8>,
    out: &mut Vec<StdinEvent>,
) -> bool {
    if let Some(db) = detach_byte {
        if let Some(pos) = chunk.iter().position(|&b| b == db) {
            if pos > 0 {
                out.push(StdinEvent::Raw(chunk[..pos].to_vec()));
            }
            out.push(StdinEvent::Detach);
            return true;
        }
    }
    if !chunk.is_empty() {
        out.push(StdinEvent::Raw(chunk.to_vec()));
    }
    false
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn partial_suffix_len(buf: &[u8], marker: &[u8]) -> usize {
    let max_k = buf.len().min(marker.len().saturating_sub(1));
    for k in (1..=max_k).rev() {
        if buf[buf.len() - k..] == marker[..k] {
            return k;
        }
    }
    0
}

fn send_input(
    writer: &Arc<std::sync::Mutex<(FramedConn<std::os::unix::net::UnixStream>, u32)>>,
    terminal_ref: TerminalRef,
    bytes: Vec<u8>,
) {
    if let Ok(mut guard) = writer.lock() {
        let req_id = guard.1;
        guard.1 = guard.1.wrapping_add(1).max(1);
        let _ = guard.0.send_message(
            req_id,
            &Message::InputRaw {
                terminal_ref,
                bytes,
            },
        );
    }
}

fn send_paste(
    writer: &Arc<std::sync::Mutex<(FramedConn<std::os::unix::net::UnixStream>, u32)>>,
    terminal_ref: TerminalRef,
    data: Vec<u8>,
) {
    if let Ok(mut guard) = writer.lock() {
        let req_id = guard.1;
        guard.1 = guard.1.wrapping_add(1).max(1);
        let _ = guard
            .0
            .send_message(req_id, &Message::InputPaste { terminal_ref, data });
    }
}

fn send_resize(
    writer: &Arc<std::sync::Mutex<(FramedConn<std::os::unix::net::UnixStream>, u32)>>,
    terminal_ref: TerminalRef,
    cols: u16,
    rows: u16,
) {
    if let Ok(mut guard) = writer.lock() {
        let req_id = guard.1;
        guard.1 = guard.1.wrapping_add(1).max(1);
        let _ = guard.0.send_message(
            req_id,
            &Message::Resize {
                terminal_ref,
                cols,
                rows,
                cell_width_px: 0,
                cell_height_px: 0,
            },
        );
    }
}

fn send_resync(
    writer: &Arc<std::sync::Mutex<(FramedConn<std::os::unix::net::UnixStream>, u32)>>,
    terminal_ref: TerminalRef,
    last_seen_seq: u64,
) {
    if let Ok(mut guard) = writer.lock() {
        let req_id = guard.1;
        guard.1 = guard.1.wrapping_add(1).max(1);
        let _ = guard.0.send_message(
            req_id,
            &Message::Resync {
                terminal_ref,
                last_seen_seq,
            },
        );
    }
}

fn render_snapshot(buf: &mut String, rows: &[GridRow], cursor: CursorState) {
    buf.clear();
    buf.push_str("\x1b[?2026h\x1b[?25l\x1b[2J");
    for (y, row) in rows.iter().enumerate() {
        render_row(buf, y as u16, row);
    }
    render_cursor(buf, cursor);
    buf.push_str("\x1b[?2026l");
}

fn render_update(buf: &mut String, dirty_rows: &[hexomux_proto::DirtyRow], cursor: CursorState) {
    buf.clear();
    buf.push_str("\x1b[?2026h\x1b[?25l");
    for dr in dirty_rows {
        render_row(buf, dr.row_index, &dr.row);
    }
    render_cursor(buf, cursor);
    buf.push_str("\x1b[?2026l");
}

fn render_row(buf: &mut String, y: u16, row: &GridRow) {
    use std::fmt::Write as _;
    let _ = write!(buf, "\x1b[{};1H\x1b[0m", usize::from(y) + 1);
    let mut cur_style = CellStyle::default();
    for cell in &row.cells {
        if cell.width == CellWidth::SpacerTail {
            continue;
        }
        if cell.style != cur_style {
            write_sgr_codes(buf, cell.style);
            cur_style = cell.style;
        }
        match &cell.content {
            CellContent::Empty => buf.push(' '),
            CellContent::Char(ch) => buf.push(*ch),
            CellContent::Grapheme(g) => buf.push_str(g),
        }
    }
    buf.push_str("\x1b[0m");
}

fn render_cursor(buf: &mut String, cursor: CursorState) {
    use std::fmt::Write as _;
    let _ = write!(
        buf,
        "\x1b[{};{}H",
        usize::from(cursor.row) + 1,
        usize::from(cursor.col) + 1
    );
    let shape_code = match (cursor.shape, cursor.blinking) {
        (CursorShape::Block | CursorShape::HollowBlock, true) => 1,
        (CursorShape::Block | CursorShape::HollowBlock, false) => 2,
        (CursorShape::Underline, true) => 3,
        (CursorShape::Underline, false) => 4,
        (CursorShape::Bar, true) => 5,
        (CursorShape::Bar, false) => 6,
    };
    let _ = write!(buf, "\x1b[{shape_code} q");
    if cursor.visible {
        buf.push_str("\x1b[?25h");
    } else {
        buf.push_str("\x1b[?25l");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn stdin_paste_parser_splits_raw_paste_and_detach_across_chunks() {
        let mut parser = StdinPasteParser::new(16);

        // Split paste start across two chunks + detach byte inside paste must NOT detach!
        let ev1 = parser.feed(b"ab\x1b[20", Some(0x1d));
        assert!(matches!(ev1.as_slice(), [StdinEvent::Raw(r)] if r == b"ab"));

        let ev2 = parser.feed(b"0~hi\x1dthere\x1b[201~xy", Some(0x1d));
        assert_eq!(ev2.len(), 2);
        assert!(matches!(&ev2[0], StdinEvent::Paste(p) if p == b"hi\x1dthere"));
        assert!(matches!(&ev2[1], StdinEvent::Raw(r) if r == b"xy"));

        // Oversized paste (>16 bytes) is dropped safely without crashing or detaching
        let ev3 = parser.feed(b"\x1b[200~0123456789abcdefOVERFLOW\x1b[201~ok", Some(0x1d));
        assert!(matches!(ev3.as_slice(), [StdinEvent::Raw(r)] if r == b"ok"));

        // Detach outside paste triggers Detach
        let ev4 = parser.feed(b"z\x1dafter", Some(0x1d));
        assert_eq!(ev4.len(), 2);
        assert!(matches!(&ev4[0], StdinEvent::Raw(r) if r == b"z"));
        assert!(matches!(&ev4[1], StdinEvent::Detach));
    }
}
