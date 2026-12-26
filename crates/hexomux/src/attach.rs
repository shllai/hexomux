use std::fs::{self, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use hexomux_proto::{
    CellAttrs, CellContent, CellStyle, CellWidth, Color, CursorShape, CursorState, FramedConn,
    GridRow, Incarnation, Message, ProtocolError, SubscribeFlags, SubscriptionPriority, TerminalId,
    TerminalRef, TerminalState,
};
use rustix::process::{kill_process, Pid, Signal};
use rustix::termios::{self, OptionalActions, Termios};

use crate::{ClientError, HexomuxClient};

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
        let _ = stdout.write_all(b"\x1b[?1049h\x1b[?25l\x1b[2J\x1b[H");
        let _ = stdout.flush();
        Ok(Self { orig })
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let mut stdout = io::stdout();
        let _ = stdout.write_all(b"\x1b[0m\x1b[?25h\x1b[?1049l");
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
    let (tref, _fps) = client.subscribe(
        opts.terminal_id,
        opts.incarnation,
        SubscriptionPriority::High,
        opts.max_fps,
        SubscribeFlags(SubscribeFlags::REQUEST_INITIAL_SNAPSHOT),
    )?;

    let is_tty = io::stdin().is_terminal() && io::stdout().is_terminal();
    let _pid_guard = AttachPidGuard::register(socket_path, tref.terminal_id).ok();
    let _raw_guard = if is_tty {
        RawModeGuard::enter().ok()
    } else {
        None
    };

    // Match remote PTY size to local TTY if attached interactively
    if is_tty && !opts.no_resize {
        if let Ok(ws) = termios::tcgetwinsize(io::stdout()) {
            if ws.ws_col > 0 && ws.ws_row > 0 {
                let _ = client.resize(tref, ws.ws_col, ws.ws_row);
            }
        }
    }

    let max_frame = client.welcome().max_frame_payload_len;
    let conn = client.into_conn();
    let stream = conn.into_inner();
    let write_stream = stream
        .try_clone()
        .map_err(|e| ClientError::Protocol(ProtocolError::Io(e)))?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));

    let stop = Arc::new(AtomicBool::new(false));
    let resize_flag = Arc::new(AtomicBool::new(false));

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
            let mut usr1 = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::user_defined1()).ok();
            let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
            let mut hup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()).ok();
            let mut winch = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change()).ok();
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

    // Spawn stdin forwarding thread if input is enabled
    if !opts.read_only {
        let in_stop = Arc::clone(&stop);
        let in_writer = Arc::clone(&writer);
        let detach_byte = opts.detach_byte;
        std::thread::spawn(move || {
            let mut stdin = io::stdin();
            let mut buf = [0u8; 4096];
            while !in_stop.load(Ordering::Relaxed) {
                match stdin.read(&mut buf) {
                    Ok(0) => {
                        // EOF on stdin (e.g. /dev/null in headless mode): stop reading stdin, stay attached until detached!
                        break;
                    }
                    Ok(n) => {
                        let slice = &buf[..n];
                        if let Some(db) = detach_byte {
                            if let Some(pos) = slice.iter().position(|&b| b == db) {
                                if pos > 0 {
                                    send_input(&in_writer, tref, slice[..pos].to_vec());
                                }
                                in_stop.store(true, Ordering::SeqCst);
                                break;
                            }
                        }
                        send_input(&in_writer, tref, slice.to_vec());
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
        if is_tty && !opts.no_resize && resize_flag.swap(false, Ordering::SeqCst) {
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
    buf.push_str("\x1b[?2026h\x1b[?25l");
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
            write_sgr(buf, cell.style);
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

fn write_sgr(buf: &mut String, style: CellStyle) {
    use std::fmt::Write as _;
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
