use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use hexomux_proto::{
    connect_unix_stream, read_frame, write_frame, Capabilities, CellAttrs, CellContent, CellWidth,
    ClipboardTarget, Color, CursorShape, ErrorCode, FragmentReassembler, Frame, FrameFlags,
    FrameHeader, FramedConn, GridRow, Incarnation, KeyCode, KeyEventKind, LifecycleEvent, Message,
    Modifiers, MouseButton, MouseEventKind, MouseTrackingMode, Opcode, ProgressState,
    ProtocolError, ScreenKind, ScrollbackAnchor, SignalKind, SubscribeFlags, SubscriptionPriority,
    TerminalEvent, TerminalId, TerminalModes, TerminalRef, TerminalState, WaitStatus,
    DEFAULT_MAX_FRAME_PAYLOAD_LEN, MAX_PASTE_LEN, MIN_FRAME_PAYLOAD_LEN, PROTOCOL_VERSION_V1,
};
use rustix::process::{kill_process, test_kill_process, Pid, Signal};

use crate::grid::{assert_grids_equal, ReferenceVt, WireGrid};

static RUN_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Configuration for running the independent headless oracle suite.
#[derive(Debug, Clone)]
pub struct OracleConfig {
    pub daemon_bin: PathBuf,
    pub cli_bin: PathBuf,
    pub filter: Option<String>,
}

/// Result of a single named oracle check.
#[derive(Debug, Clone)]
pub struct CheckOutcome {
    pub name: &'static str,
    pub elapsed: Duration,
    pub result: Result<String, String>,
}

struct TempWorkspace {
    root: PathBuf,
}

impl TempWorkspace {
    fn new(tag: &str) -> Result<Self, String> {
        let seq = RUN_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("hexomux-oracle-{tag}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).map_err(|e| format!("failed to create temp dir: {e}"))?;
        Ok(Self { root })
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn write_bytes(&self, name: &str, bytes: &[u8]) -> Result<PathBuf, String> {
        let p = self.path(name);
        fs::write(&p, bytes).map_err(|e| format!("failed to write {}: {e}", p.display()))?;
        Ok(p)
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// External `hexomuxd` child process wrapper (black-box, zero daemon crate dependency).
struct ExternalDaemon {
    child: Option<Child>,
}

impl ExternalDaemon {
    fn start(daemon_bin: &Path, socket_path: &Path, manifest_path: &Path) -> Result<Self, String> {
        Self::start_with_args(daemon_bin, socket_path, manifest_path, &[])
    }

    fn start_with_args(
        daemon_bin: &Path,
        socket_path: &Path,
        manifest_path: &Path,
        extra_args: &[&str],
    ) -> Result<Self, String> {
        let mut cmd = Command::new(daemon_bin);
        cmd.arg("--socket")
            .arg(socket_path)
            .arg("--manifest")
            .arg(manifest_path)
            .arg("--default-fps")
            .arg("120");
        for a in extra_args {
            cmd.arg(a);
        }
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("failed to spawn {}: {e}", daemon_bin.display()))?;

        let mut daemon = Self { child: Some(child) };

        // Wait until the Unix socket accepts a connection (up to 5s)
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if socket_path.exists() && connect_unix_stream(socket_path).is_ok() {
                return Ok(daemon);
            }
            if let Some(ref mut c) = daemon.child {
                if let Ok(Some(status)) = c.try_wait() {
                    return Err(format!("hexomuxd exited prematurely with {status}"));
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Err(format!(
            "timed out waiting for hexomuxd socket at {}",
            socket_path.display()
        ))
    }

    fn stop_gracefully(&mut self) -> Result<(), String> {
        let Some(mut child) = self.child.take() else {
            return Ok(());
        };
        if let Some(pid) = Pid::from_raw(child.id() as i32) {
            let _ = kill_process(pid, Signal::TERM);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() {
                        return Err(format!("hexomuxd exited with non-zero status: {status}"));
                    }
                    return Ok(());
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(e) => return Err(format!("wait on hexomuxd failed: {e}")),
            }
        }
        let _ = child.kill();
        let _ = child.wait();
        Err("hexomuxd did not exit cleanly within 5s of SIGTERM".into())
    }
}

impl Drop for ExternalDaemon {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            if let Some(pid) = Pid::from_raw(child.id() as i32) {
                let _ = kill_process(pid, Signal::TERM);
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Independent Wire Protocol v1 oracle client built solely on `hexomux-proto`.
struct OracleConn {
    conn: FramedConn<UnixStream>,
    next_req_id: u32,
}

impl OracleConn {
    fn connect(
        socket_path: &Path,
        caps: Capabilities,
        max_frame_payload_len: u32,
    ) -> Result<Self, String> {
        let stream = connect_unix_stream(socket_path)
            .map_err(|e| format!("connect {} failed: {e}", socket_path.display()))?;
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .map_err(|e| e.to_string())?;
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .map_err(|e| e.to_string())?;

        let mut conn = FramedConn::new(stream);
        conn.set_max_frame_payload(max_frame_payload_len);
        conn.send_message(
            1,
            &Message::Hello {
                client_min_version: PROTOCOL_VERSION_V1,
                client_max_version: PROTOCOL_VERSION_V1,
                capabilities: caps,
                max_frame_payload_len,
                client_name: "hexomux-oracle".into(),
            },
        )
        .map_err(|e| format!("HELLO failed: {e}"))?;

        let (_, msg) = conn
            .recv_message()
            .map_err(|e| format!("WELCOME recv failed: {e}"))?;
        match msg {
            Message::Welcome {
                negotiated_version,
                max_frame_payload_len: negotiated_max,
                ..
            } => {
                if negotiated_version != PROTOCOL_VERSION_V1 {
                    return Err(format!("unexpected protocol version {negotiated_version}"));
                }
                conn.set_max_frame_payload(negotiated_max);
                Ok(Self {
                    conn,
                    next_req_id: 2,
                })
            }
            other => Err(format!("expected WELCOME, got {other:?}")),
        }
    }

    fn alloc_id(&mut self) -> u32 {
        let id = self.next_req_id;
        self.next_req_id = self.next_req_id.wrapping_add(1).max(1);
        id
    }

    fn rpc(&mut self, msg: &Message, grid: Option<&mut WireGrid>) -> Result<Message, String> {
        let req_id = self.alloc_id();
        self.conn
            .send_message(req_id, msg)
            .map_err(|e| format!("send {:?} failed: {e}", msg.opcode()))?;

        let mut grid_opt = grid;
        loop {
            let (resp_id, resp) = self
                .conn
                .recv_message()
                .map_err(|e| format!("recv reply to {:?} failed: {e}", msg.opcode()))?;
            if resp_id == 0 {
                if let Some(ref mut g) = grid_opt {
                    g.apply(&resp)?;
                }
                continue;
            }
            if resp_id != req_id {
                continue;
            }
            if let Message::Error { code, message, .. } = resp {
                return Err(format!("server error {code:?}: {message}"));
            }
            return Ok(resp);
        }
    }

    fn rpc_expect_error(&mut self, msg: &Message) -> Result<ErrorCode, String> {
        let req_id = self.alloc_id();
        self.conn
            .send_message(req_id, msg)
            .map_err(|e| format!("send {:?} failed: {e}", msg.opcode()))?;
        loop {
            let (resp_id, resp) = self
                .conn
                .recv_message()
                .map_err(|e| format!("recv error reply failed: {e}"))?;
            if resp_id == 0 {
                continue;
            }
            if resp_id == req_id {
                return match resp {
                    Message::Error { code, .. } => Ok(code),
                    other => Err(format!("expected Error, got {other:?}")),
                };
            }
        }
    }

    /// Pump incoming frames until `predicate(grid)` becomes true or `timeout` elapses.
    fn wait_grid<F>(
        &mut self,
        grid: &mut WireGrid,
        timeout: Duration,
        mut predicate: F,
    ) -> Result<(), String>
    where
        F: FnMut(&WireGrid) -> bool,
    {
        if predicate(grid) {
            return Ok(());
        }
        let deadline = Instant::now() + timeout;
        let _ = self
            .conn
            .stream()
            .set_read_timeout(Some(Duration::from_millis(50)));
        let res = loop {
            if predicate(grid) {
                break Ok(());
            }
            if Instant::now() >= deadline {
                break Err("timed out waiting for expected grid state".into());
            }
            match self.conn.recv_message() {
                Ok((_, msg)) => {
                    grid.apply(&msg)?;
                }
                Err(ProtocolError::Io(ref e))
                    if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    continue;
                }
                Err(e) => break Err(format!("recv while waiting for grid failed: {e}")),
            }
        };
        let _ = self
            .conn
            .stream()
            .set_read_timeout(Some(Duration::from_secs(5)));
        res
    }

    fn create_driver_terminal(
        &mut self,
        cols: u16,
        rows: u16,
        cwd: &Path,
    ) -> Result<(TerminalRef, WireGrid), String> {
        let script = "stty -opost -echo 2>/dev/null; printf 'READY\\r\\n'; \
                      while IFS= read -r f; do \
                        [ \"$f\" = \"QUIT\" ] && break; \
                        cat \"$f\"; \
                      done";
        let resp = self.rpc(
            &Message::TerminalCreate {
                cols,
                rows,
                argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
                cwd: Some(cwd.to_string_lossy().into_owned()),
                env: Vec::new(),
            },
            None,
        )?;
        let tref = match resp {
            Message::TerminalCreateResponse { info } => info.terminal_ref,
            other => return Err(format!("expected TerminalCreateResponse, got {other:?}")),
        };

        let mut grid = WireGrid::default();
        self.rpc(
            &Message::Subscribe {
                terminal_id: tref.terminal_id,
                incarnation: Some(tref.incarnation),
                priority: SubscriptionPriority::High,
                max_fps: 120,
                flags: SubscribeFlags(SubscribeFlags::REQUEST_INITIAL_SNAPSHOT),
            },
            Some(&mut grid),
        )?;

        self.wait_grid(&mut grid, Duration::from_secs(4), |g| {
            g.contains_text("READY")
        })?;
        Ok((tref, grid))
    }

    fn feed_driver_phase(
        &mut self,
        tref: TerminalRef,
        grid: &mut WireGrid,
        ws: &TempWorkspace,
        phase_name: &str,
        raw_bytes: &[u8],
    ) -> Result<(), String> {
        let file = ws.write_bytes(phase_name, raw_bytes)?;
        let cmd = format!("{}\n", file.to_string_lossy());
        self.rpc(
            &Message::InputRaw {
                terminal_ref: tref,
                bytes: cmd.into_bytes(),
            },
            Some(grid),
        )?;
        Ok(())
    }

    fn close_terminal(&mut self, tref: TerminalRef) -> Result<(), String> {
        self.rpc(
            &Message::TerminalClose {
                terminal_ref: tref,
                force: true,
            },
            None,
        )?;
        Ok(())
    }
}

/// Run the full independent headless differential verification suite.
pub fn run_suite(cfg: &OracleConfig) -> Vec<CheckOutcome> {
    type CheckFn = fn(&OracleConfig) -> Result<String, String>;
    let checks: Vec<(&'static str, CheckFn)> = vec![
        (
            "normal_screen_sgr_cursor_modes",
            check_normal_screen_sgr_cursor_modes,
        ),
        ("alternate_screen_switch", check_alternate_screen_switch),
        ("truecolor_rgb_and_bce", check_truecolor_rgb_and_bce),
        ("wide_cjk_and_spacer_head", check_wide_cjk_and_spacer_head),
        (
            "emoji_and_grapheme_clusters",
            check_emoji_and_grapheme_clusters,
        ),
        ("erase_operations", check_erase_operations),
        ("scroll_and_scroll_regions", check_scroll_and_scroll_regions),
        (
            "soft_wrap_and_resize_reflow",
            check_soft_wrap_and_resize_reflow,
        ),
        (
            "fragmented_frames_and_interleaving",
            check_fragmented_frames_and_interleaving,
        ),
        (
            "multi_subscriber_grid_streaming",
            check_multi_subscriber_grid_streaming,
        ),
        (
            "reconnect_resync_and_disconnect_survival",
            check_reconnect_resync_and_disconnect_survival,
        ),
        (
            "daemon_restart_manifest_restorable",
            check_daemon_restart_manifest_restorable,
        ),
        (
            "cli_lifecycle_and_clean_teardown",
            check_cli_lifecycle_and_clean_teardown,
        ),
        (
            "interactive_shell_and_editor_input",
            check_interactive_shell_and_editor_input,
        ),
        (
            "interactive_ownership_and_observer_rejection",
            check_interactive_ownership_and_observer_rejection,
        ),
        (
            "stale_incarnation_respawn_and_close_races",
            check_stale_incarnation_respawn_and_close_races,
        ),
        (
            "safe_resize_propagation_to_all_viewers",
            check_safe_resize_propagation_to_all_viewers,
        ),
        (
            "programmatic_cli_send_capture_wait_while_sibling_focused",
            check_programmatic_cli_send_capture_wait_while_sibling_focused,
        ),
        (
            "paged_scrollback_anchors_truncation_alt_screen_reflow",
            check_paged_scrollback_anchors_truncation_alt_screen_reflow,
        ),
        (
            "ordered_events_resync_no_replay_and_extended_input",
            check_ordered_events_resync_no_replay_and_extended_input,
        ),
        (
            "capability_downgrade_and_negative_matrix",
            check_capability_downgrade_and_negative_matrix,
        ),
        (
            "pty_self_identity_env_and_secret_hygiene",
            check_pty_self_identity_env_and_secret_hygiene,
        ),
        (
            "terminal_metadata_describe_labels_and_cwd_checkpoint",
            check_terminal_metadata_describe_labels_and_cwd_checkpoint,
        ),
        (
            "ownership_takeover_and_lifecycle_push_stream",
            check_ownership_takeover_and_lifecycle_push_stream,
        ),
    ];

    let mut outcomes = Vec::new();
    for (name, func) in checks {
        if let Some(ref f) = cfg.filter {
            if !name.contains(f.as_str()) {
                continue;
            }
        }
        let t0 = Instant::now();
        let result = func(cfg);
        outcomes.push(CheckOutcome {
            name,
            elapsed: t0.elapsed(),
            result,
        });
    }
    outcomes
}

/// Helper: run a single-phase differential comparison starting from a clean screen reset.
#[allow(clippy::too_many_arguments)]
fn run_differential_phase(
    client: &mut OracleConn,
    tref: TerminalRef,
    grid: &mut WireGrid,
    ref_vt: &mut ReferenceVt,
    ws: &TempWorkspace,
    phase: &str,
    payload: &[u8],
    sentinel: &str,
) -> Result<(), String> {
    client.feed_driver_phase(tref, grid, ws, phase, payload)?;
    ref_vt.feed(payload);
    let expected = ref_vt.snapshot()?;

    client.wait_grid(grid, Duration::from_secs(4), |g| {
        g.contains_text(sentinel)
            && g.screen == expected.screen
            && g.cursor == expected.cursor
            && g.modes == expected.modes
    })?;
    assert_grids_equal(phase, grid, &expected)
}

fn check_normal_screen_sgr_cursor_modes(cfg: &OracleConfig) -> Result<String, String> {
    let ws = TempWorkspace::new("normal")?;
    let sock = ws.path("hexomux.sock");
    let manifest = ws.path("manifest.json");
    let mut daemon = ExternalDaemon::start(&cfg.daemon_bin, &sock, &manifest)?;

    let mut restricted = OracleConn::connect(
        &sock,
        Capabilities::FRAGMENTATION,
        DEFAULT_MAX_FRAME_PAYLOAD_LEN,
    )?;
    // Verify capability gating rejects unnegotiated CAP_SCROLLBACK opcode cleanly!
    let err_code = restricted.rpc_expect_error(&Message::ScrollbackGet {
        terminal_ref: TerminalRef::new(1, 1),
        anchor: hexomux_proto::ScrollbackAnchor::OffsetFromBottom(0),
        limit: 10,
    })?;
    if err_code != ErrorCode::CapabilityNotNegotiated {
        return Err(format!(
            "expected CapabilityNotNegotiated for unnegotiated SCROLLBACK_GET, got {err_code:?}"
        ));
    }
    drop(restricted);

    let mut client =
        OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;

    let (tref, mut grid) = client.create_driver_terminal(80, 24, &ws.root)?;
    let mut ref_vt = ReferenceVt::new(80, 24)?;
    ref_vt.feed(b"READY\r\n");

    let payload = concat!(
        "\x1b[2J\x1b[H",
        "\x1b[1mBOLD\x1b[0m ",
        "\x1b[2mFAINT\x1b[0m ",
        "\x1b[3mITALIC\x1b[0m ",
        "\x1b[4mUL\x1b[0m ",
        "\x1b[7mINV\x1b[0m ",
        "\x1b[9mSTRIKE\x1b[0m ",
        "\x1b[53mOVER\x1b[0m\r\n",
        "\x1b[38;5;196mRED256\x1b[48;5;21mBLUEBG\x1b[0m\r\n",
        "\x1b[?1h\x1b[?2004h\x1b[?1000h\x1b[?1006h",
        "\x1b[5 q", // blinking bar cursor
        "DONE_NORMAL"
    )
    .as_bytes();

    run_differential_phase(
        &mut client,
        tref,
        &mut grid,
        &mut ref_vt,
        &ws,
        "p1.bin",
        payload,
        "DONE_NORMAL",
    )?;

    if grid.cursor.shape != CursorShape::Bar || !grid.cursor.blinking {
        return Err(format!("unexpected cursor state: {:?}", grid.cursor));
    }
    if (grid.modes.0 & TerminalModes::BRACKETED_PASTE) == 0
        || (grid.modes.0 & TerminalModes::APPLICATION_CURSOR_KEYS) == 0
        || (grid.modes.0 & TerminalModes::MOUSE_SGR_EXT) == 0
    {
        return Err(format!(
            "missing expected mode bits in 0x{:08x}",
            grid.modes.0
        ));
    }

    // Cursor hidden test
    let hide_payload = b"\x1b[?25l\x1b[4;1HHIDDEN_CUR";
    run_differential_phase(
        &mut client,
        tref,
        &mut grid,
        &mut ref_vt,
        &ws,
        "p2.bin",
        hide_payload,
        "HIDDEN_CUR",
    )?;
    if grid.cursor.visible {
        return Err("expected cursor.visible == false after CSI ? 25 l".into());
    }

    client.close_terminal(tref)?;
    daemon.stop_gracefully()?;
    Ok(format!(
        "exact cell+cursor+mode match (snaps={}, updates={})",
        grid.snapshots_received, grid.updates_received
    ))
}

fn check_alternate_screen_switch(cfg: &OracleConfig) -> Result<String, String> {
    let ws = TempWorkspace::new("altscreen")?;
    let sock = ws.path("hexomux.sock");
    let manifest = ws.path("manifest.json");
    let mut daemon = ExternalDaemon::start(&cfg.daemon_bin, &sock, &manifest)?;
    let mut client =
        OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;

    let (tref, mut grid) = client.create_driver_terminal(60, 16, &ws.root)?;
    let mut ref_vt = ReferenceVt::new(60, 16)?;
    ref_vt.feed(b"READY\r\n");

    let normal_bytes = b"\x1b[2J\x1b[HPRIMARY_LINE_0\r\nPRIMARY_LINE_1";
    run_differential_phase(
        &mut client,
        tref,
        &mut grid,
        &mut ref_vt,
        &ws,
        "norm.bin",
        normal_bytes,
        "PRIMARY_LINE_1",
    )?;

    let snaps_before_alt = grid.snapshots_received;
    let enter_alt = b"\x1b[?1049h\x1b[H\x1b[32mALT_SCREEN_TOP\x1b[0m";
    run_differential_phase(
        &mut client,
        tref,
        &mut grid,
        &mut ref_vt,
        &ws,
        "alt1.bin",
        enter_alt,
        "ALT_SCREEN_TOP",
    )?;
    if grid.screen != ScreenKind::Alternate || grid.snapshots_received <= snaps_before_alt {
        return Err("entering alternate screen must emit an atomic GRID_SNAPSHOT".into());
    }

    // Dirty-row update inside alt screen
    let updates_before = grid.updates_received;
    let alt_delta = b"\x1b[5;1HALT_DELTA_ROW_5";
    run_differential_phase(
        &mut client,
        tref,
        &mut grid,
        &mut ref_vt,
        &ws,
        "alt2.bin",
        alt_delta,
        "ALT_DELTA_ROW_5",
    )?;
    if grid.updates_received <= updates_before {
        return Err("expected incremental GRID_UPDATE inside alt screen".into());
    }

    // Leave alt screen -> atomic snapshot restoring primary screen
    let snaps_before_leave = grid.snapshots_received;
    let leave_alt = b"\x1b[?1049l\x1b[3;1HRESTORED_OK";
    run_differential_phase(
        &mut client,
        tref,
        &mut grid,
        &mut ref_vt,
        &ws,
        "alt3.bin",
        leave_alt,
        "RESTORED_OK",
    )?;
    if grid.screen != ScreenKind::Normal || grid.snapshots_received <= snaps_before_leave {
        return Err("leaving alternate screen must emit an atomic GRID_SNAPSHOT".into());
    }
    if !grid.contains_text("PRIMARY_LINE_0") || grid.contains_text("ALT_SCREEN_TOP") {
        return Err("primary screen contents were not cleanly restored".into());
    }

    client.close_terminal(tref)?;
    daemon.stop_gracefully()?;
    Ok("Normal <-> Alternate atomic snapshot transitions & restore verified".into())
}

fn check_truecolor_rgb_and_bce(cfg: &OracleConfig) -> Result<String, String> {
    let ws = TempWorkspace::new("truecolor")?;
    let sock = ws.path("hexomux.sock");
    let manifest = ws.path("manifest.json");
    let mut daemon = ExternalDaemon::start(&cfg.daemon_bin, &sock, &manifest)?;
    let mut client =
        OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;

    let (tref, mut grid) = client.create_driver_terminal(64, 12, &ws.root)?;
    let mut ref_vt = ReferenceVt::new(64, 12)?;
    ref_vt.feed(b"READY\r\n");

    let mut payload = String::from("\x1b[2J\x1b[H");
    for x in 0..32u8 {
        let r = x * 8;
        let g = 255 - x * 8;
        let b = (x * 5) % 255;
        payload.push_str(&format!("\x1b[38;2;{r};{g};{b};48;2;{b};{r};{g}m#"));
    }
    payload.push_str("\x1b[0m\r\n");
    // Colored curly underline + dashed underline
    payload.push_str("\x1b[4:3;58;2;255;128;0mCURLY\x1b[4:5;58;2;0;200;255mDASH\x1b[0m\r\n");
    // BCE RGB background fill with EL (CSI K)
    payload.push_str("\x1b[48;2;33;66;99mBCE\x1b[K\x1b[0m\r\nTC_DONE");

    run_differential_phase(
        &mut client,
        tref,
        &mut grid,
        &mut ref_vt,
        &ws,
        "tc.bin",
        payload.as_bytes(),
        "TC_DONE",
    )?;

    // Explicit semantic checks on RGB, colored curly underline, and BCE empty cells
    let curly_cell = &grid.rows_data[1].cells[0];
    if curly_cell.style.underline_color != Color::Rgb(255, 128, 0)
        || (curly_cell.style.attrs.0 & CellAttrs::UNDERLINE_CURLY) == 0
    {
        return Err(format!("curly underline cell mismatch: {curly_cell:?}"));
    }
    let bce_empty = &grid.rows_data[2].cells[20];
    if bce_empty.content != CellContent::Empty || bce_empty.style.bg != Color::Rgb(33, 66, 99) {
        return Err(format!("BCE RGB background cell mismatch: {bce_empty:?}"));
    }

    client.close_terminal(tref)?;
    daemon.stop_gracefully()?;
    Ok("24-bit RGB gradient, colored curly/dashed underlines, and BCE fill verified".into())
}

fn check_wide_cjk_and_spacer_head(cfg: &OracleConfig) -> Result<String, String> {
    let ws = TempWorkspace::new("cjk")?;
    let sock = ws.path("hexomux.sock");
    let manifest = ws.path("manifest.json");
    let mut daemon = ExternalDaemon::start(&cfg.daemon_bin, &sock, &manifest)?;
    let mut client =
        OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;

    // Odd-column width (11 cols): 9 ASCII chars + wide char triggers SpacerHead at col 10 + wrap!
    let (tref, mut grid) = client.create_driver_terminal(11, 8, &ws.root)?;
    let mut ref_vt = ReferenceVt::new(11, 8)?;
    ref_vt.feed(b"READY\r\n");

    let payload = "\x1b[2J\x1b[H漢字A\r\n0123456789漢X\r\nCJK_OK".as_bytes();
    run_differential_phase(
        &mut client,
        tref,
        &mut grid,
        &mut ref_vt,
        &ws,
        "cjk.bin",
        payload,
        "CJK_OK",
    )?;

    let r0 = &grid.rows_data[0];
    if r0.cells[0].content != CellContent::Char('漢')
        || r0.cells[0].width != CellWidth::Wide
        || r0.cells[1].width != CellWidth::SpacerTail
        || r0.cells[4].content != CellContent::Char('A')
    {
        return Err(format!("row 0 CJK layout mismatch: {:?}", r0.cells));
    }

    let r1 = &grid.rows_data[1];
    let r2 = &grid.rows_data[2];
    if !r1.flags.is_wrapped()
        || r1.cells[10].width != CellWidth::SpacerHead
        || r2.cells[0].content != CellContent::Char('漢')
        || r2.cells[0].width != CellWidth::Wide
        || r2.cells[1].width != CellWidth::SpacerTail
        || r2.cells[2].content != CellContent::Char('X')
    {
        return Err(format!(
            "SpacerHead wrap mismatch: r1.flags={:?} r1[10]={:?} r2[0..3]={:?}",
            r1.flags,
            r1.cells[10],
            &r2.cells[0..3]
        ));
    }

    client.close_terminal(tref)?;
    daemon.stop_gracefully()?;
    Ok("Wide CJK, SpacerTail, and end-of-row SpacerHead soft-wrap verified".into())
}

fn check_emoji_and_grapheme_clusters(cfg: &OracleConfig) -> Result<String, String> {
    let ws = TempWorkspace::new("emoji")?;
    let sock = ws.path("hexomux.sock");
    let manifest = ws.path("manifest.json");
    let mut daemon = ExternalDaemon::start(&cfg.daemon_bin, &sock, &manifest)?;
    let mut client =
        OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;

    let (tref, mut grid) = client.create_driver_terminal(40, 8, &ws.root)?;
    let mut ref_vt = ReferenceVt::new(40, 8)?;
    ref_vt.feed(b"READY\r\n");

    let payload = concat!(
        "\x1b[2J\x1b[H",
        "e\u{0301}|",
        "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}|",
        "\u{1F1FA}\u{1F1F8}|",
        "\u{1F44D}\u{1F3FD}|",
        "\r\nEMOJI_OK"
    )
    .as_bytes();

    run_differential_phase(
        &mut client,
        tref,
        &mut grid,
        &mut ref_vt,
        &ws,
        "emoji.bin",
        payload,
        "EMOJI_OK",
    )?;

    let r0 = &grid.rows_data[0];
    if r0.cells[0].content != CellContent::Grapheme("e\u{0301}".into())
        || r0.cells[2].content
            != CellContent::Grapheme("\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}".into())
        || r0.cells[2].width != CellWidth::Wide
        || r0.cells[4].content != CellContent::Char('|')
    {
        return Err(format!(
            "grapheme cluster cells mismatch: {:?}",
            &r0.cells[0..12]
        ));
    }

    client.close_terminal(tref)?;
    daemon.stop_gracefully()?;
    Ok("combining diacritics, ZWJ family, flag, and skin-tone graphemes verified".into())
}

fn check_erase_operations(cfg: &OracleConfig) -> Result<String, String> {
    let ws = TempWorkspace::new("erase")?;
    let sock = ws.path("hexomux.sock");
    let manifest = ws.path("manifest.json");
    let mut daemon = ExternalDaemon::start(&cfg.daemon_bin, &sock, &manifest)?;
    let mut client =
        OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;

    let (tref, mut grid) = client.create_driver_terminal(30, 8, &ws.root)?;
    let mut ref_vt = ReferenceVt::new(30, 8)?;
    ref_vt.feed(b"READY\r\n");

    // Fill 6 rows with X, then test EL (0K, 1K, 2K), ECH (nX), ED (0J)
    let mut fill = String::from("\x1b[2J\x1b[H");
    for y in 0..6 {
        fill.push_str(&format!("ROW{y}_ABCDEFGHIJKLMNOPQRSTUV"));
        if y < 5 {
            fill.push_str("\r\n");
        }
    }
    fill.push_str("\x1b[8;1HFILL_OK");
    run_differential_phase(
        &mut client,
        tref,
        &mut grid,
        &mut ref_vt,
        &ws,
        "e1.bin",
        fill.as_bytes(),
        "FILL_OK",
    )?;

    let erases = concat!(
        "\x1b[1;6H\x1b[0K",  // row 0: erase from col 5 to EOL
        "\x1b[2;6H\x1b[1K",  // row 1: erase from SOL to col 5
        "\x1b[3;1H\x1b[2K",  // row 2: erase entire line
        "\x1b[4;5H\x1b[4X",  // row 3: ECH 4 chars at col 4
        "\x1b[5;10H\x1b[0J", // erase from row 4 col 9 to end of screen
        "\x1b[8;1HERASE_OK"
    )
    .as_bytes();

    run_differential_phase(
        &mut client,
        tref,
        &mut grid,
        &mut ref_vt,
        &ws,
        "e2.bin",
        erases,
        "ERASE_OK",
    )?;

    client.close_terminal(tref)?;
    daemon.stop_gracefully()?;
    Ok("EL (0K/1K/2K), ECH (nX), and ED (0J/2J) differential match verified".into())
}

fn check_scroll_and_scroll_regions(cfg: &OracleConfig) -> Result<String, String> {
    let ws = TempWorkspace::new("scroll")?;
    let sock = ws.path("hexomux.sock");
    let manifest = ws.path("manifest.json");
    let mut daemon = ExternalDaemon::start(&cfg.daemon_bin, &sock, &manifest)?;
    let mut client =
        OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;

    let (tref, mut grid) = client.create_driver_terminal(40, 10, &ws.root)?;
    let mut ref_vt = ReferenceVt::new(40, 10)?;
    ref_vt.feed(b"READY\r\n");

    // 1. Scroll 30 lines through a 10-row viewport -> populates scrollback
    let mut scroll_buf = String::from("\x1b[2J\x1b[H");
    for i in 0..30 {
        scroll_buf.push_str(&format!("SCROLL_LINE_{i:02}\r\n"));
    }
    scroll_buf.push_str("SB_DONE");
    run_differential_phase(
        &mut client,
        tref,
        &mut grid,
        &mut ref_vt,
        &ws,
        "s1.bin",
        scroll_buf.as_bytes(),
        "SB_DONE",
    )?;
    if grid.scrollback_lines < 20 {
        return Err(format!(
            "expected scrollback_lines >= 20, got {}",
            grid.scrollback_lines
        ));
    }

    // 2. DECSTBM scroll region (rows 3..=7), keeping header (rows 1..=2) and footer (rows 8..=10) pinned
    let region_payload = concat!(
        "\x1b[2J\x1b[H",
        "HEADER_0\r\nHEADER_1\r\n",
        "BODY_0\r\nBODY_1\r\nBODY_2\r\nBODY_3\r\nBODY_4\r\n",
        "FOOTER_0\r\nFOOTER_1\r\nFOOTER_2",
        "\x1b[3;7r", // set scroll region rows 3..=7 (1-based)
        "\x1b[7;1H", // cursor at bottom of region
        "\r\nNEW_A\r\nNEW_B",
        "\x1b[r", // reset scroll region
        "\x1b[10;20HREG_OK"
    )
    .as_bytes();

    run_differential_phase(
        &mut client,
        tref,
        &mut grid,
        &mut ref_vt,
        &ws,
        "s2.bin",
        region_payload,
        "REG_OK",
    )?;

    if grid.row_text_trimmed(0) != "HEADER_0" || grid.row_text_trimmed(7) != "FOOTER_0" {
        return Err("DECSTBM scroll region failed to preserve header/footer rows".into());
    }

    client.close_terminal(tref)?;
    daemon.stop_gracefully()?;
    Ok(format!(
        "viewport scroll (scrollback_lines={}) and DECSTBM scroll region verified",
        grid.scrollback_lines
    ))
}

fn check_soft_wrap_and_resize_reflow(cfg: &OracleConfig) -> Result<String, String> {
    let ws = TempWorkspace::new("wrap_resize")?;
    let sock = ws.path("hexomux.sock");
    let manifest = ws.path("manifest.json");
    let mut daemon = ExternalDaemon::start(&cfg.daemon_bin, &sock, &manifest)?;
    let mut client =
        OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;

    let (tref, mut grid) = client.create_driver_terminal(20, 8, &ws.root)?;
    let mut ref_vt = ReferenceVt::new(20, 8)?;
    ref_vt.feed(b"READY\r\n");

    let wrap_payload = b"\x1b[2J\x1b[H0123456789abcdefghij0123456789\r\nHARD_LINE\r\nWRAP_OK";
    run_differential_phase(
        &mut client,
        tref,
        &mut grid,
        &mut ref_vt,
        &ws,
        "w1.bin",
        wrap_payload,
        "WRAP_OK",
    )?;
    if !grid.rows_data[0].flags.is_wrapped() || grid.rows_data[1].flags.is_wrapped() {
        return Err(format!(
            "unexpected wrap flags: r0={:?} r1={:?}",
            grid.rows_data[0].flags, grid.rows_data[1].flags
        ));
    }

    // Resize 20x8 -> 40x10 -> verify atomic snapshot + reflow + differential match!
    let snaps_before = grid.snapshots_received;
    client.rpc(
        &Message::Resize {
            terminal_ref: tref,
            cols: 40,
            rows: 10,
            cell_width_px: 0,
            cell_height_px: 0,
        },
        Some(&mut grid),
    )?;
    ref_vt.resize(40, 10)?;
    let expected = ref_vt.snapshot()?;

    client.wait_grid(&mut grid, Duration::from_secs(4), |g| {
        g.cols == 40 && g.rows == 10 && g.snapshots_received > snaps_before
    })?;
    assert_grids_equal("after_resize_40x10", &grid, &expected)?;
    if grid.row_text_trimmed(0) != "0123456789abcdefghij0123456789" {
        return Err(format!(
            "wrapped line did not reflow on widen: {:?}",
            grid.row_text_trimmed(0)
        ));
    }

    // Also verify child PTY actually receives TIOCSWINSZ / SIGWINCH by checking `stty size`.
    // Use `sleep 5 & wait` so POSIX /bin/sh (dash on Linux, bash/zsh on macOS) runs the WINCH trap
    // immediately instead of deferring it until `sleep` exits.
    let stty_out = ws.path("stty_size.txt");
    let stty_cmd = format!(
        "trap 'stty size > {p}.tmp && mv {p}.tmp {p}; exit 0' WINCH; stty size > {p}.init.tmp && mv {p}.init.tmp {p}.init; sleep 5 & wait",
        p = stty_out.display()
    );
    let resp = client.rpc(
        &Message::TerminalCreate {
            cols: 50,
            rows: 15,
            argv: vec!["/bin/sh".into(), "-c".into(), stty_cmd],
            cwd: Some(ws.root.to_string_lossy().into_owned()),
            env: Vec::new(),
        },
        None,
    )?;
    let tref2 = match resp {
        Message::TerminalCreateResponse { info } => info.terminal_ref,
        other => return Err(format!("expected create response, got {other:?}")),
    };
    // Wait for initial stty size file
    let init_path = PathBuf::from(format!("{}.init", stty_out.display()));
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !init_path.exists() {
        std::thread::sleep(Duration::from_millis(20));
    }
    // Acquire interactive ownership before resizing tref2 (safe resize requires active interactive owner)
    client.rpc(
        &Message::Subscribe {
            terminal_id: tref2.terminal_id,
            incarnation: Some(tref2.incarnation),
            priority: SubscriptionPriority::High,
            max_fps: 60,
            flags: SubscribeFlags(SubscribeFlags::REQUEST_INITIAL_SNAPSHOT),
        },
        None,
    )?;
    client.rpc(
        &Message::Resize {
            terminal_ref: tref2,
            cols: 91,
            rows: 27,
            cell_width_px: 0,
            cell_height_px: 0,
        },
        None,
    )?;
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut observed = String::new();
    while Instant::now() < deadline {
        if let Ok(s) = fs::read_to_string(&stty_out) {
            if !s.trim().is_empty() {
                observed = s.trim().to_owned();
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if observed != "27 91" {
        return Err(format!(
            "child PTY did not observe SIGWINCH / TIOCSWINSZ 27 91 (got `{observed}`)"
        ));
    }

    client.close_terminal(tref)?;
    client.close_terminal(tref2)?;
    daemon.stop_gracefully()?;
    Ok("soft-wrap, widen reflow, atomic resize snapshot, and child SIGWINCH verified".into())
}

fn check_fragmented_frames_and_interleaving(cfg: &OracleConfig) -> Result<String, String> {
    let ws = TempWorkspace::new("frag")?;
    let sock = ws.path("hexomux.sock");
    let manifest = ws.path("manifest.json");
    let mut daemon = ExternalDaemon::start(&cfg.daemon_bin, &sock, &manifest)?;

    // Negotiate minimum frame ceiling (16 KiB) to force multi-frame fragmentation on a 240x60 RGB grid!
    let mut raw_stream = connect_unix_stream(&sock).map_err(|e| e.to_string())?;
    raw_stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;
    raw_stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;

    let max_frame = MIN_FRAME_PAYLOAD_LEN;
    let hello = Message::Hello {
        client_min_version: PROTOCOL_VERSION_V1,
        client_max_version: PROTOCOL_VERSION_V1,
        capabilities: Capabilities::ALL_V1,
        max_frame_payload_len: max_frame,
        client_name: "hexomux-oracle-frag".into(),
    };
    for f in hello
        .to_frames(1, max_frame, 1)
        .map_err(|e| e.to_string())?
    {
        write_frame(&mut raw_stream, &f, max_frame).map_err(|e| e.to_string())?;
    }

    let mut reassembler = FragmentReassembler::new();
    let recv_msg = |stream: &mut UnixStream,
                    reasm: &mut FragmentReassembler,
                    frag_frames: &mut u64|
     -> Result<(u32, Message), String> {
        loop {
            let frame = read_frame(stream, max_frame).map_err(|e| e.to_string())?;
            if frame.header.flags.is_fragmented() {
                *frag_frames += 1;
            }
            if let Some(r) = reasm.push(frame).map_err(|e| e.to_string())? {
                return Message::from_reassembled(&r).map_err(|e| e.to_string());
            }
        }
    };

    let mut frag_frames_seen = 0u64;
    let (_, welcome) = recv_msg(&mut raw_stream, &mut reassembler, &mut frag_frames_seen)?;
    match welcome {
        Message::Welcome {
            max_frame_payload_len,
            ..
        } if max_frame_payload_len == max_frame => {}
        other => return Err(format!("unexpected WELCOME for frag check: {other:?}")),
    }

    // Build a 240x60 grid with unique RGB styles per cell so the snapshot exceeds 16 KiB by >5x!
    let mut payload = String::from("\x1b[2J\x1b[H");
    for y in 0..60u16 {
        for x in 0..240u16 {
            let r = ((x * 3 + y * 5) % 256) as u8;
            let g = ((x * 7 + y * 11) % 256) as u8;
            let b = ((x * 13 + y * 17) % 256) as u8;
            let ch = (b'A' + ((x + y) % 26) as u8) as char;
            payload.push_str(&format!("\x1b[38;2;{r};{g};{b}m{ch}"));
        }
        if y < 59 {
            payload.push_str("\r\n");
        }
    }
    payload.push_str("\x1b[0m\x1b[60;230HFRAG_END");
    let pfile = ws.write_bytes("big_rgb.bin", payload.as_bytes())?;

    let script = format!(
        "stty -opost -echo 2>/dev/null; cat '{}'; sleep 5",
        pfile.display()
    );
    let create_req = Message::TerminalCreate {
        cols: 240,
        rows: 60,
        argv: vec!["/bin/sh".into(), "-c".into(), script],
        cwd: Some(ws.root.to_string_lossy().into_owned()),
        env: Vec::new(),
    };
    for f in create_req
        .to_frames(2, max_frame, 2)
        .map_err(|e| e.to_string())?
    {
        write_frame(&mut raw_stream, &f, max_frame).map_err(|e| e.to_string())?;
    }
    let tref = loop {
        let (rid, msg) = recv_msg(&mut raw_stream, &mut reassembler, &mut frag_frames_seen)?;
        if rid == 2 {
            match msg {
                Message::TerminalCreateResponse { info } => break info.terminal_ref,
                other => return Err(format!("expected create resp, got {other:?}")),
            }
        }
    };

    // Wait briefly so the 240x60 RGB screen is fully rendered in the daemon before subscribing
    let mut ref_vt = ReferenceVt::new(240, 60)?;
    ref_vt.feed(payload.as_bytes());
    let expected = ref_vt.snapshot()?;

    // Subscribe and keep requesting RESYNC until FRAG_END is on screen so we observe a full fragmented snapshot!
    let sub_req = Message::Subscribe {
        terminal_id: tref.terminal_id,
        incarnation: Some(tref.incarnation),
        priority: SubscriptionPriority::High,
        max_fps: 60,
        flags: SubscribeFlags(SubscribeFlags::REQUEST_INITIAL_SNAPSHOT),
    };
    for f in sub_req
        .to_frames(3, max_frame, 3)
        .map_err(|e| e.to_string())?
    {
        write_frame(&mut raw_stream, &f, max_frame).map_err(|e| e.to_string())?;
    }

    let mut grid = WireGrid::default();
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline && !grid.contains_text("FRAG_END") {
        let (_, msg) = recv_msg(&mut raw_stream, &mut reassembler, &mut frag_frames_seen)?;
        grid.apply(&msg)?;
    }
    if !grid.contains_text("FRAG_END") {
        return Err("timed out waiting for 240x60 RGB frame".into());
    }

    // Trigger an explicit RESYNC + concurrent PING to force a full >16KiB fragmented GRID_SNAPSHOT!
    frag_frames_seen = 0;
    let resync = Message::Resync {
        terminal_ref: tref,
        last_seen_seq: 0,
    };
    for f in resync
        .to_frames(4, max_frame, 4)
        .map_err(|e| e.to_string())?
    {
        write_frame(&mut raw_stream, &f, max_frame).map_err(|e| e.to_string())?;
    }
    let ping = Message::Ping {
        nonce: 0xDEAD_BEEF,
        timestamp_us: 42,
    };
    for f in ping.to_frames(5, max_frame, 5).map_err(|e| e.to_string())? {
        write_frame(&mut raw_stream, &f, max_frame).map_err(|e| e.to_string())?;
    }

    let mut got_resync_snap = false;
    let mut got_pong = false;
    let mut saw_first_and_last = (false, false);
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && (!got_resync_snap || !got_pong) {
        let frame = read_frame(&mut raw_stream, max_frame).map_err(|e| e.to_string())?;
        if frame.header.flags.is_fragmented() {
            frag_frames_seen += 1;
            if (frame.header.flags.0 & FrameFlags::FRAGMENT_FIRST) != 0 {
                saw_first_and_last.0 = true;
            }
            if (frame.header.flags.0 & FrameFlags::FRAGMENT_LAST) != 0 {
                saw_first_and_last.1 = true;
            }
        }
        if let Some(r) = reassembler.push(frame).map_err(|e| e.to_string())? {
            let (rid, msg) = Message::from_reassembled(&r).map_err(|e| e.to_string())?;
            match msg {
                Message::GridSnapshot { .. } => {
                    grid.apply(&msg)?;
                    got_resync_snap = true;
                }
                Message::Pong {
                    nonce: 0xDEAD_BEEF, ..
                } if rid == 5 => {
                    got_pong = true;
                }
                _ => {}
            }
        }
    }

    if !got_resync_snap || !got_pong || frag_frames_seen < 2 || saw_first_and_last != (true, true) {
        return Err(format!(
            "fragmentation check failed: snap={got_resync_snap} pong={got_pong} frag_frames={frag_frames_seen} first_last={saw_first_and_last:?}"
        ));
    }
    assert_grids_equal("fragmented_240x60_rgb", &grid, &expected)?;

    // Cleanly close terminal
    let close = Message::TerminalClose {
        terminal_ref: tref,
        force: true,
    };
    for f in close
        .to_frames(6, max_frame, 6)
        .map_err(|e| e.to_string())?
    {
        write_frame(&mut raw_stream, &f, max_frame).map_err(|e| e.to_string())?;
    }
    daemon.stop_gracefully()?;
    Ok(format!(
        "240x60 RGB snapshot fragmented into {frag_frames_seen} wire frames (<={max_frame}B) + concurrent PONG + exact cell match"
    ))
}

fn check_multi_subscriber_grid_streaming(cfg: &OracleConfig) -> Result<String, String> {
    let ws = TempWorkspace::new("multisub")?;
    let sock = ws.path("hexomux.sock");
    let manifest = ws.path("manifest.json");
    let mut daemon = ExternalDaemon::start(&cfg.daemon_bin, &sock, &manifest)?;

    let mut sub1 = OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;
    let mut sub2 = OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;

    let (tref, mut grid1) = sub1.create_driver_terminal(48, 12, &ws.root)?;
    let mut grid2 = WireGrid::default();
    sub2.rpc(
        &Message::Subscribe {
            terminal_id: tref.terminal_id,
            incarnation: Some(tref.incarnation),
            priority: SubscriptionPriority::Low,
            max_fps: 20,
            flags: SubscribeFlags(SubscribeFlags::REQUEST_INITIAL_SNAPSHOT),
        },
        Some(&mut grid2),
    )?;
    sub2.wait_grid(&mut grid2, Duration::from_secs(3), |g| {
        g.contains_text("READY")
    })?;

    let mut ref_vt = ReferenceVt::new(48, 12)?;
    ref_vt.feed(b"READY\r\n");

    // Emit 3 rapid bursts across different rows; both subscribers (High/120fps & Low/20fps)
    // must converge to the exact same final reference grid without sequence gaps!
    let p1 = b"\x1b[2J\x1b[H\x1b[38;2;250;100;50mBURST_1\x1b[0m\r\n";
    let p2 = b"BURST_2 \x1b[1mBOLD\x1b[0m\r\n";
    let p3 = b"BURST_3_FINAL";
    sub1.feed_driver_phase(tref, &mut grid1, &ws, "m1.bin", p1)?;
    sub1.feed_driver_phase(tref, &mut grid1, &ws, "m2.bin", p2)?;
    sub1.feed_driver_phase(tref, &mut grid1, &ws, "m3.bin", p3)?;
    ref_vt.feed(p1);
    ref_vt.feed(p2);
    ref_vt.feed(p3);
    let expected = ref_vt.snapshot()?;

    sub1.wait_grid(&mut grid1, Duration::from_secs(4), |g| {
        g.contains_text("BURST_3_FINAL")
    })?;
    sub2.wait_grid(&mut grid2, Duration::from_secs(4), |g| {
        g.contains_text("BURST_3_FINAL")
    })?;

    assert_grids_equal("multi_sub_high", &grid1, &expected)?;
    assert_grids_equal("multi_sub_low_coalesced", &grid2, &expected)?;

    sub1.close_terminal(tref)?;
    daemon.stop_gracefully()?;
    Ok(format!(
        "2 independent subscribers converged identically (high updates={}, low updates={})",
        grid1.updates_received, grid2.updates_received
    ))
}

fn check_reconnect_resync_and_disconnect_survival(cfg: &OracleConfig) -> Result<String, String> {
    let ws = TempWorkspace::new("reconnect")?;
    let sock = ws.path("hexomux.sock");
    let manifest = ws.path("manifest.json");
    let mut daemon = ExternalDaemon::start(&cfg.daemon_bin, &sock, &manifest)?;

    // Client A creates a live interactive terminal and subscribes
    let mut client_a =
        OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;
    let resp = client_a.rpc(
        &Message::TerminalCreate {
            cols: 60,
            rows: 12,
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                "stty -echo 2>/dev/null; printf 'BOOT_A\\n'; while IFS= read -r line; do printf 'ECHO:%s\\n' \"$line\"; [ \"$line\" = \"EXIT\" ] && break; done".into(),
            ],
            cwd: Some(ws.root.to_string_lossy().into_owned()),
            env: Vec::new(),
        },
        None,
    )?;
    let tref = match resp {
        Message::TerminalCreateResponse { info } => info.terminal_ref,
        other => return Err(format!("expected create resp, got {other:?}")),
    };

    let mut grid_a = WireGrid::default();
    client_a.rpc(
        &Message::Subscribe {
            terminal_id: tref.terminal_id,
            incarnation: Some(tref.incarnation),
            priority: SubscriptionPriority::High,
            max_fps: 60,
            flags: SubscribeFlags(SubscribeFlags::REQUEST_INITIAL_SNAPSHOT),
        },
        Some(&mut grid_a),
    )?;
    client_a.wait_grid(&mut grid_a, Duration::from_secs(4), |g| {
        g.contains_text("BOOT_A")
    })?;

    // Test explicit RESYNC on Client A
    let snaps_before = grid_a.snapshots_received;
    client_a.rpc(
        &Message::Resync {
            terminal_ref: tref,
            last_seen_seq: grid_a.frame_seq,
        },
        Some(&mut grid_a),
    )?;
    client_a.wait_grid(&mut grid_a, Duration::from_secs(3), |g| {
        g.snapshots_received > snaps_before && g.contains_text("BOOT_A")
    })?;

    // Abruptly disconnect Client A (drop socket without UNSUBSCRIBE or CLOSE!)
    drop(client_a);
    std::thread::sleep(Duration::from_millis(100));

    // Client B connects fresh -> terminal MUST still be Running and responsive!
    let mut client_b =
        OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;
    let list_resp = client_b.rpc(&Message::TerminalList, None)?;
    let found = match list_resp {
        Message::TerminalListResponse { terminals } => {
            terminals.into_iter().find(|t| t.terminal_ref == tref)
        }
        other => return Err(format!("expected list resp, got {other:?}")),
    };
    let Some(info) = found else {
        return Err("terminal vanished after client disconnect!".into());
    };
    if info.state != TerminalState::Running {
        return Err(format!(
            "terminal did not stay Running after client disconnect: {:?}",
            info.state
        ));
    }

    let mut grid_b = WireGrid::default();
    client_b.rpc(
        &Message::Subscribe {
            terminal_id: tref.terminal_id,
            incarnation: Some(tref.incarnation),
            priority: SubscriptionPriority::High,
            max_fps: 60,
            flags: SubscribeFlags(SubscribeFlags::REQUEST_INITIAL_SNAPSHOT),
        },
        Some(&mut grid_b),
    )?;
    client_b.wait_grid(&mut grid_b, Duration::from_secs(3), |g| {
        g.contains_text("BOOT_A")
    })?;

    client_b.rpc(
        &Message::InputText {
            terminal_ref: tref,
            text: "ALIVE_AFTER_DISCONNECT\n".into(),
        },
        Some(&mut grid_b),
    )?;
    client_b.wait_grid(&mut grid_b, Duration::from_secs(3), |g| {
        g.contains_text("ECHO:ALIVE_AFTER_DISCONNECT")
    })?;

    client_b.close_terminal(tref)?;
    daemon.stop_gracefully()?;
    Ok("RESYNC, abrupt client disconnect survival, and fresh reconnect verified".into())
}

fn check_daemon_restart_manifest_restorable(cfg: &OracleConfig) -> Result<String, String> {
    let ws = TempWorkspace::new("restart")?;
    let sock = ws.path("hexomux.sock");
    let manifest_path = ws.path("manifest.json");
    let work_dir = ws.path("work_cwd");
    fs::create_dir_all(&work_dir).map_err(|e| e.to_string())?;
    let marker = ws.path("launched.marker");

    let cmd_script = format!(
        "pwd > '{m}.tmp' && mv '{m}.tmp' '{m}'; printf 'LAUNCHED_IN_%s\\n' \"$(pwd)\"; sleep 30",
        m = marker.display()
    );

    // 1. Start daemon #1 and create 2 terminals with labels and custom cwd
    let mut daemon1 = ExternalDaemon::start(&cfg.daemon_bin, &sock, &manifest_path)?;
    let mut client1 =
        OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;

    let create1 = client1.rpc(
        &Message::TerminalCreate {
            cols: 96,
            rows: 32,
            argv: vec!["/bin/sh".into(), "-c".into(), cmd_script],
            cwd: Some(work_dir.to_string_lossy().into_owned()),
            env: vec![
                ("HEXOMUX_LABEL_role".into(), "builder".into()),
                ("CUSTOM_FLAG".into(), "yes".into()),
            ],
        },
        None,
    )?;
    let tref1 = match create1 {
        Message::TerminalCreateResponse { info } => info.terminal_ref,
        other => return Err(format!("expected create1 resp, got {other:?}")),
    };

    // Wait for initial launch marker so we know the command actually ran once
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !marker.exists() {
        std::thread::sleep(Duration::from_millis(20));
    }
    if !marker.exists() {
        return Err("initial terminal command did not create marker file".into());
    }

    // Verify plain-JSON manifest on disk has exact descriptor fields and zero UI concepts
    let raw_json = fs::read_to_string(&manifest_path)
        .map_err(|e| format!("manifest not written to {}: {e}", manifest_path.display()))?;
    let parsed: serde_json::Value =
        serde_json::from_str(&raw_json).map_err(|e| format!("invalid manifest JSON: {e}"))?;
    let terms = parsed["terminals"]
        .as_array()
        .ok_or_else(|| "manifest.terminals is not an array".to_string())?;
    if terms.len() != 1
        || terms[0]["terminal_id"].as_u64() != Some(tref1.terminal_id.0)
        || terms[0]["cols"].as_u64() != Some(96)
        || terms[0]["rows"].as_u64() != Some(32)
        || terms[0]["labels"]["role"].as_str() != Some("builder")
    {
        return Err(format!("unexpected manifest contents: {raw_json}"));
    }

    // 2. Gracefully stop daemon #1, remove marker file, and start daemon #2 on the same manifest!
    drop(client1);
    daemon1.stop_gracefully()?;
    let _ = fs::remove_file(&marker);

    let mut daemon2 = ExternalDaemon::start(&cfg.daemon_bin, &sock, &manifest_path)?;
    // Give 300ms to prove daemon #2 NEVER silently launches saved commands on boot!
    std::thread::sleep(Duration::from_millis(300));
    if marker.exists() {
        return Err("VIOLATION: daemon silently launched a saved terminal command on boot!".into());
    }

    let mut client2 =
        OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;
    let list2 = client2.rpc(&Message::TerminalList, None)?;
    let restored = match list2 {
        Message::TerminalListResponse { terminals } => terminals,
        other => return Err(format!("expected list2 resp, got {other:?}")),
    };
    if restored.len() != 1 {
        return Err(format!(
            "expected 1 restored terminal, got {}",
            restored.len()
        ));
    }
    let r0 = &restored[0];
    if r0.terminal_ref != tref1
        || r0.cols != 96
        || r0.rows != 32
        || r0.state != TerminalState::Restorable
    {
        return Err(format!(
            "restored terminal descriptor mismatch (must be Restorable with CAP_RESTORABLE_STATE): {r0:?}"
        ));
    }

    // Legacy client without CAP_RESTORABLE_STATE must receive Exited { None, None } for backward compatibility!
    let mut legacy_client =
        OracleConn::connect(&sock, Capabilities::V1_BASE, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;
    let legacy_list = legacy_client.rpc(&Message::TerminalList, None)?;
    let legacy_restored = match legacy_list {
        Message::TerminalListResponse { terminals } => terminals,
        other => return Err(format!("expected legacy list resp, got {other:?}")),
    };
    if legacy_restored.len() != 1
        || legacy_restored[0].state
            != (TerminalState::Exited {
                exit_code: None,
                signal: None,
            })
    {
        return Err(format!(
            "legacy client without CAP_RESTORABLE_STATE should see Exited{{None,None}}, got {:?}",
            legacy_restored
        ));
    }
    drop(legacy_client);

    // 3. Explicitly respawn with EMPTY argv/cwd/env -> must restore saved descriptor!
    let respawn_resp = client2.rpc(
        &Message::TerminalRespawn {
            terminal_ref: tref1,
            argv: Vec::new(),
            cwd: None,
            env: Vec::new(),
        },
        None,
    )?;
    let new_info = match respawn_resp {
        Message::TerminalRespawnResponse { info } => info,
        other => return Err(format!("expected respawn resp, got {other:?}")),
    };
    if new_info.terminal_ref.terminal_id != tref1.terminal_id
        || new_info.terminal_ref.incarnation.0 != tref1.incarnation.0 + 1
        || new_info.state != TerminalState::Running
    {
        return Err(format!("unexpected respawn info: {new_info:?}"));
    }

    // Marker MUST now be created with the saved cwd!
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !marker.exists() {
        std::thread::sleep(Duration::from_millis(20));
    }
    let recorded_cwd = fs::read_to_string(&marker)
        .map_err(|_| "respawned terminal did not execute saved command".to_string())?;
    let canon_expected = fs::canonicalize(&work_dir).unwrap_or_else(|_| work_dir.clone());
    let canon_actual = fs::canonicalize(recorded_cwd.trim())
        .unwrap_or_else(|_| PathBuf::from(recorded_cwd.trim()));
    if canon_actual != canon_expected {
        return Err(format!(
            "respawned cwd mismatch: got {:?}, expected {:?}",
            canon_actual, canon_expected
        ));
    }

    // Stale incarnation must be rejected cleanly
    let stale_err = client2.rpc_expect_error(&Message::TerminalSignal {
        terminal_ref: tref1, // old incarnation 1!
        signal: SignalKind::SigTerm,
    })?;
    if stale_err != ErrorCode::IncarnationMismatch {
        return Err(format!(
            "expected IncarnationMismatch on stale ref, got {stale_err:?}"
        ));
    }

    client2.close_terminal(new_info.terminal_ref)?;
    daemon2.stop_gracefully()?;
    Ok("plain-JSON manifest reload as exited/restorable, zero boot auto-launch, explicit respawn verified".into())
}

fn check_cli_lifecycle_and_clean_teardown(cfg: &OracleConfig) -> Result<String, String> {
    let ws = TempWorkspace::new("cli")?;
    let sock = ws.path("hexomux.sock");
    let manifest_path = ws.path("manifest.json");
    let pid_file = ws.path("child.pid");
    let mut daemon = ExternalDaemon::start(&cfg.daemon_bin, &sock, &manifest_path)?;

    let run_cli = |args: &[&str]| -> Result<String, String> {
        let out = Command::new(&cfg.cli_bin)
            .arg("--socket")
            .arg(&sock)
            .args(args)
            .output()
            .map_err(|e| format!("failed to run hexomux {:?}: {e}", args))?;
        if !out.status.success() {
            return Err(format!(
                "hexomux {:?} failed ({}): {}",
                args,
                out.status,
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    };

    // 1. ping
    let pong = run_cli(&["ping"])?;
    if !pong.contains("pong server=hexomuxd") {
        return Err(format!("unexpected ping output: {pong}"));
    }

    // 2. create
    let create_script = format!("echo $$ > '{}'; exec sleep 60", pid_file.display());
    let created_json = run_cli(&[
        "create",
        "--cols",
        "80",
        "--rows",
        "24",
        "--label",
        "suite=oracle",
        "--json",
        "--",
        "/bin/sh",
        "-c",
        &create_script,
    ])?;
    let created: serde_json::Value =
        serde_json::from_str(&created_json).map_err(|e| e.to_string())?;
    let tid = created["terminal_id"]
        .as_u64()
        .ok_or_else(|| format!("missing terminal_id in {created_json}"))?;
    let tid_str = tid.to_string();

    // Wait for child PID file so we can verify zero-leak teardown at the end!
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut child_pid_raw = 0i32;
    while Instant::now() < deadline {
        if let Ok(s) = fs::read_to_string(&pid_file) {
            if let Ok(p) = s.trim().parse::<i32>() {
                child_pid_raw = p;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if child_pid_raw <= 0 {
        return Err("CLI-created child did not record its PID".into());
    }

    // 3. list
    let list_out = run_cli(&["list", "--json"])?;
    let listed: serde_json::Value = serde_json::from_str(&list_out).map_err(|e| e.to_string())?;
    if listed.as_array().map(Vec::len) != Some(1) {
        return Err(format!("expected 1 terminal in list, got {list_out}"));
    }

    // 4. attach (background headless) + detach -> terminal must stay alive!
    let mut attach_child = Command::new(&cfg.cli_bin)
        .arg("--socket")
        .arg(&sock)
        .args(["attach", &tid_str])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to spawn hexomux attach: {e}"))?;

    // Wait for attach pidfile registration
    let attach_dir = sock.parent().unwrap_or(&ws.root).join("attached");
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if fs::read_dir(&attach_dir)
            .ok()
            .and_then(|mut it| it.next())
            .is_some()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    let detach_out = run_cli(&["detach", &tid_str])?;
    if !detach_out.contains("state=running") {
        return Err(format!("unexpected detach output: {detach_out}"));
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut attach_exited = false;
    while Instant::now() < deadline {
        if matches!(attach_child.try_wait(), Ok(Some(_))) {
            attach_exited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if !attach_exited {
        let _ = attach_child.kill();
        let _ = attach_child.wait();
        return Err("hexomux attach did not exit cleanly upon hexomux detach".into());
    }

    // 5. signal TERM + wait
    run_cli(&["signal", &tid_str, "TERM"])?;
    let wait_out = run_cli(&["wait", &tid_str, "--timeout-ms", "4000", "--json"])?;
    let waited: serde_json::Value = serde_json::from_str(&wait_out).map_err(|e| e.to_string())?;
    if waited["status"].as_str() != Some("exited") {
        return Err(format!("expected exited after SIGTERM, got {wait_out}"));
    }

    // 6. respawn with quick command + wait for exit code 42
    let respawn_out = run_cli(&[
        "respawn", &tid_str, "--json", "--", "/bin/sh", "-c", "exit 42",
    ])?;
    let respawned: serde_json::Value =
        serde_json::from_str(&respawn_out).map_err(|e| e.to_string())?;
    if respawned["incarnation"].as_u64() != Some(2) {
        return Err(format!(
            "expected incarnation 2 on respawn, got {respawn_out}"
        ));
    }
    let wait2_out = run_cli(&["wait", &tid_str, "--timeout-ms", "4000", "--json"])?;
    let waited2: serde_json::Value = serde_json::from_str(&wait2_out).map_err(|e| e.to_string())?;
    if waited2["status"].as_str() != Some("exited") || waited2["exit_code"].as_i64() != Some(42) {
        return Err(format!("expected exit_code=42, got {wait2_out}"));
    }

    // 7. close -> removes terminal from registry & manifest
    run_cli(&["close", &tid_str])?;
    let list_after = run_cli(&["list", "--json"])?;
    let after_arr: serde_json::Value =
        serde_json::from_str(&list_after).map_err(|e| e.to_string())?;
    if after_arr.as_array().map(Vec::len) != Some(0) {
        return Err(format!(
            "expected 0 terminals after close, got {list_after}"
        ));
    }

    // 8. Clean teardown: stop daemon, verify socket unlinked & original child process gone!
    daemon.stop_gracefully()?;
    if sock.exists() {
        return Err("Unix socket was not unlinked on graceful daemon shutdown".into());
    }
    if let Some(pid) = Pid::from_raw(child_pid_raw) {
        if test_kill_process(pid).is_ok() {
            return Err(format!(
                "leaked child process {child_pid_raw} still alive after teardown!"
            ));
        }
    }

    let _ = TerminalId(tid);
    Ok(
        "CLI create/list/attach/detach/signal/wait/respawn/close + zero-leak teardown verified"
            .into(),
    )
}

fn find_program_in_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn check_interactive_shell_and_editor_input(cfg: &OracleConfig) -> Result<String, String> {
    let ws = TempWorkspace::new("shell_editor")?;
    let sock = ws.path("hexomux.sock");
    let manifest = ws.path("manifest.json");
    let mut daemon = ExternalDaemon::start(&cfg.daemon_bin, &sock, &manifest)?;
    let mut client =
        OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;

    // 1. Interactive shell: UTF-8 text, special keys, Ctrl+C interrupt, and bounded bracketed paste
    let resp = client.rpc(
        &Message::TerminalCreate {
            cols: 80,
            rows: 24,
            argv: vec!["/bin/sh".into(), "-i".into()],
            cwd: Some(ws.root.to_string_lossy().into_owned()),
            env: vec![
                ("PS1".into(), "HMX$ ".into()),
                ("LC_ALL".into(), "C.UTF-8".into()),
            ],
        },
        None,
    )?;
    let shell_ref = match resp {
        Message::TerminalCreateResponse { info } => info.terminal_ref,
        other => return Err(format!("expected create resp, got {other:?}")),
    };
    let mut shell_grid = WireGrid::default();
    client.rpc(
        &Message::Subscribe {
            terminal_id: shell_ref.terminal_id,
            incarnation: Some(shell_ref.incarnation),
            priority: SubscriptionPriority::High,
            max_fps: 60,
            flags: SubscribeFlags(SubscribeFlags::REQUEST_INITIAL_SNAPSHOT),
        },
        Some(&mut shell_grid),
    )?;
    client.wait_grid(&mut shell_grid, Duration::from_secs(4), |g| {
        g.contains_text("HMX$")
    })?;

    // UTF-8 text + Enter key
    client.rpc(
        &Message::InputText {
            terminal_ref: shell_ref,
            text: "printf 'UTF8:%s\\n' 'café 漢字 🚀'".into(),
        },
        Some(&mut shell_grid),
    )?;
    client.rpc(
        &Message::InputKey {
            terminal_ref: shell_ref,
            key: KeyCode::Enter,
            modifiers: Modifiers::NONE,
            event_kind: KeyEventKind::Press,
        },
        Some(&mut shell_grid),
    )?;
    client.wait_grid(&mut shell_grid, Duration::from_secs(4), |g| {
        g.contains_text("UTF8:café 漢字 🚀")
    })?;

    // Ctrl+C modifier interrupts a running foreground `sleep 30`
    client.rpc(
        &Message::InputText {
            terminal_ref: shell_ref,
            text: "sleep 30".into(),
        },
        Some(&mut shell_grid),
    )?;
    client.rpc(
        &Message::InputKey {
            terminal_ref: shell_ref,
            key: KeyCode::Enter,
            modifiers: Modifiers::NONE,
            event_kind: KeyEventKind::Press,
        },
        Some(&mut shell_grid),
    )?;
    std::thread::sleep(Duration::from_millis(120));
    client.rpc(
        &Message::InputKey {
            terminal_ref: shell_ref,
            key: KeyCode::Char('c'),
            modifiers: Modifiers(Modifiers::CTRL),
            event_kind: KeyEventKind::Press,
        },
        Some(&mut shell_grid),
    )?;
    client.rpc(
        &Message::InputText {
            terminal_ref: shell_ref,
            text: "echo AFTER_CTRLC_OK".into(),
        },
        Some(&mut shell_grid),
    )?;
    client.rpc(
        &Message::InputKey {
            terminal_ref: shell_ref,
            key: KeyCode::Enter,
            modifiers: Modifiers::NONE,
            event_kind: KeyEventKind::Press,
        },
        Some(&mut shell_grid),
    )?;
    client.wait_grid(&mut shell_grid, Duration::from_secs(4), |g| {
        g.contains_text("AFTER_CTRLC_OK")
    })?;

    // Unsubscribe from shell_ref before creating/subscribing paste_ref on the same connection
    client.rpc(
        &Message::Unsubscribe {
            terminal_id: shell_ref.terminal_id,
        },
        None,
    )?;

    // Bounded bracketed paste with breakout sanitization (\x1b[201~ and \x1b[200~ stripped)
    // Expected sanitized bytes: "\x1b[200~" (6) + "LINE1\n" (6) + "SAFE_LINE2!!" (12) + "\x1b[201~" (6) = 30 bytes
    let paste_out = ws.path("paste_capture.bin");
    let paste_script = format!(
        "stty raw -echo 2>/dev/null; printf '\\033[?2004hPASTE_READY\\r\\n'; dd bs=1 count=30 of='{}' 2>/dev/null; printf '\\033[?2004lPASTE_DONE\\r\\n'; stty sane 2>/dev/null",
        paste_out.display()
    );
    let resp_p = client.rpc(
        &Message::TerminalCreate {
            cols: 80,
            rows: 12,
            argv: vec!["/bin/sh".into(), "-c".into(), paste_script],
            cwd: Some(ws.root.to_string_lossy().into_owned()),
            env: Vec::new(),
        },
        None,
    )?;
    let paste_ref = match resp_p {
        Message::TerminalCreateResponse { info } => info.terminal_ref,
        other => return Err(format!("expected paste terminal resp, got {other:?}")),
    };
    let mut paste_grid = WireGrid::default();
    client.rpc(
        &Message::Subscribe {
            terminal_id: paste_ref.terminal_id,
            incarnation: Some(paste_ref.incarnation),
            priority: SubscriptionPriority::High,
            max_fps: 60,
            flags: SubscribeFlags(SubscribeFlags::REQUEST_INITIAL_SNAPSHOT),
        },
        Some(&mut paste_grid),
    )?;
    client.wait_grid(&mut paste_grid, Duration::from_secs(4), |g| {
        g.contains_text("PASTE_READY") && (g.modes.0 & TerminalModes::BRACKETED_PASTE) != 0
    })?;

    // Payload with embedded \x1b[201~ breakout attempt; sanitized length = 6 + 20 + 6 = 32 bytes
    client.rpc(
        &Message::InputPaste {
            terminal_ref: paste_ref,
            data: b"LINE1\n\x1b[201~SAFE_LINE2\x1b[200~!!".to_vec(),
        },
        Some(&mut paste_grid),
    )?;
    client.wait_grid(&mut paste_grid, Duration::from_secs(4), |g| {
        g.contains_text("PASTE_DONE")
    })?;
    let captured_paste = fs::read(&paste_out).map_err(|e| format!("read paste_out: {e}"))?;
    let expected_paste = b"\x1b[200~LINE1\nSAFE_LINE2!!\x1b[201~";
    if captured_paste != expected_paste {
        return Err(format!(
            "bracketed paste mismatch: got {:?}, expected {:?}",
            String::from_utf8_lossy(&captured_paste),
            String::from_utf8_lossy(expected_paste)
        ));
    }

    // Verify bounded paste ceiling at wire layer (> MAX_PASTE_LEN rejected)
    let oversized = Message::InputPaste {
        terminal_ref: shell_ref,
        data: vec![b'A'; MAX_PASTE_LEN + 1],
    };
    if oversized.encode_payload().is_ok() {
        return Err("expected oversized InputPaste (> MAX_PASTE_LEN) to be rejected".into());
    }

    client.rpc(
        &Message::Unsubscribe {
            terminal_id: paste_ref.terminal_id,
        },
        None,
    )?;

    // 2. Real terminal editor (vim preferred, nano fallback)
    let edited_file = ws.path("edited.txt");
    let (editor_label, editor_argv, use_vim) = if let Some(vim) = find_program_in_path("vim") {
        (
            "vim",
            vec![
                vim.to_string_lossy().into_owned(),
                "-u".into(),
                "NONE".into(),
                "-N".into(),
                "-n".into(),
                "-c".into(),
                "set backspace=indent,eol,start".into(),
                edited_file.to_string_lossy().into_owned(),
            ],
            true,
        )
    } else if let Some(nano) = find_program_in_path("nano") {
        (
            "nano",
            vec![
                nano.to_string_lossy().into_owned(),
                edited_file.to_string_lossy().into_owned(),
            ],
            false,
        )
    } else {
        return Err("neither `vim` nor `nano` found on PATH".into());
    };

    let resp_ed = client.rpc(
        &Message::TerminalCreate {
            cols: 80,
            rows: 24,
            argv: editor_argv,
            cwd: Some(ws.root.to_string_lossy().into_owned()),
            env: vec![("TERM".into(), "xterm-256color".into())],
        },
        None,
    )?;
    let ed_ref = match resp_ed {
        Message::TerminalCreateResponse { info } => info.terminal_ref,
        other => return Err(format!("expected editor create resp, got {other:?}")),
    };
    let mut ed_grid = WireGrid::default();
    client.rpc(
        &Message::Subscribe {
            terminal_id: ed_ref.terminal_id,
            incarnation: Some(ed_ref.incarnation),
            priority: SubscriptionPriority::High,
            max_fps: 60,
            flags: SubscribeFlags(SubscribeFlags::REQUEST_INITIAL_SNAPSHOT),
        },
        Some(&mut ed_grid),
    )?;
    client.wait_grid(&mut ed_grid, Duration::from_secs(5), |g| {
        g.screen == ScreenKind::Alternate
    })?;

    if use_vim {
        // Enter insert mode, type UTF-8 + Backspace correction + paste + Escape + :wq + Enter
        client.rpc(
            &Message::InputKey {
                terminal_ref: ed_ref,
                key: KeyCode::Char('i'),
                modifiers: Modifiers::NONE,
                event_kind: KeyEventKind::Press,
            },
            Some(&mut ed_grid),
        )?;
        client.rpc(
            &Message::InputText {
                terminal_ref: ed_ref,
                text: "Hello HexoMux café 漢字".into(),
            },
            Some(&mut ed_grid),
        )?;
        client.rpc(
            &Message::InputKey {
                terminal_ref: ed_ref,
                key: KeyCode::Enter,
                modifiers: Modifiers::NONE,
                event_kind: KeyEventKind::Press,
            },
            Some(&mut ed_grid),
        )?;
        client.rpc(
            &Message::InputText {
                terminal_ref: ed_ref,
                text: "EditXX".into(),
            },
            Some(&mut ed_grid),
        )?;
        for _ in 0..2 {
            client.rpc(
                &Message::InputKey {
                    terminal_ref: ed_ref,
                    key: KeyCode::Backspace,
                    modifiers: Modifiers::NONE,
                    event_kind: KeyEventKind::Press,
                },
                Some(&mut ed_grid),
            )?;
        }
        client.rpc(
            &Message::InputText {
                terminal_ref: ed_ref,
                text: "_OK".into(),
            },
            Some(&mut ed_grid),
        )?;
        client.rpc(
            &Message::InputKey {
                terminal_ref: ed_ref,
                key: KeyCode::Enter,
                modifiers: Modifiers::NONE,
                event_kind: KeyEventKind::Press,
            },
            Some(&mut ed_grid),
        )?;
        client.rpc(
            &Message::InputPaste {
                terminal_ref: ed_ref,
                data: "Pasted line 🚀".as_bytes().to_vec(),
            },
            Some(&mut ed_grid),
        )?;
        client.wait_grid(&mut ed_grid, Duration::from_secs(4), |g| {
            g.contains_text("Pasted line")
        })?;
        client.rpc(
            &Message::InputKey {
                terminal_ref: ed_ref,
                key: KeyCode::Escape,
                modifiers: Modifiers::NONE,
                event_kind: KeyEventKind::Press,
            },
            Some(&mut ed_grid),
        )?;
        client.rpc(
            &Message::InputText {
                terminal_ref: ed_ref,
                text: ":wq".into(),
            },
            Some(&mut ed_grid),
        )?;
        client.rpc(
            &Message::InputKey {
                terminal_ref: ed_ref,
                key: KeyCode::Enter,
                modifiers: Modifiers::NONE,
                event_kind: KeyEventKind::Press,
            },
            Some(&mut ed_grid),
        )?;
    } else {
        // nano fallback
        client.rpc(
            &Message::InputText {
                terminal_ref: ed_ref,
                text: "Hello HexoMux café 漢字".into(),
            },
            Some(&mut ed_grid),
        )?;
        client.rpc(
            &Message::InputKey {
                terminal_ref: ed_ref,
                key: KeyCode::Enter,
                modifiers: Modifiers::NONE,
                event_kind: KeyEventKind::Press,
            },
            Some(&mut ed_grid),
        )?;
        client.rpc(
            &Message::InputText {
                terminal_ref: ed_ref,
                text: "Edit_OK".into(),
            },
            Some(&mut ed_grid),
        )?;
        client.rpc(
            &Message::InputKey {
                terminal_ref: ed_ref,
                key: KeyCode::Enter,
                modifiers: Modifiers::NONE,
                event_kind: KeyEventKind::Press,
            },
            Some(&mut ed_grid),
        )?;
        client.rpc(
            &Message::InputPaste {
                terminal_ref: ed_ref,
                data: "Pasted line 🚀".as_bytes().to_vec(),
            },
            Some(&mut ed_grid),
        )?;
        client.wait_grid(&mut ed_grid, Duration::from_secs(4), |g| {
            g.contains_text("Pasted line")
        })?;
        // Ctrl+O, Enter, Ctrl+X
        client.rpc(
            &Message::InputKey {
                terminal_ref: ed_ref,
                key: KeyCode::Char('o'),
                modifiers: Modifiers(Modifiers::CTRL),
                event_kind: KeyEventKind::Press,
            },
            Some(&mut ed_grid),
        )?;
        client.rpc(
            &Message::InputKey {
                terminal_ref: ed_ref,
                key: KeyCode::Enter,
                modifiers: Modifiers::NONE,
                event_kind: KeyEventKind::Press,
            },
            Some(&mut ed_grid),
        )?;
        client.rpc(
            &Message::InputKey {
                terminal_ref: ed_ref,
                key: KeyCode::Char('x'),
                modifiers: Modifiers(Modifiers::CTRL),
                event_kind: KeyEventKind::Press,
            },
            Some(&mut ed_grid),
        )?;
    }

    let wait_resp = client.rpc(
        &Message::TerminalWait {
            terminal_ref: ed_ref,
            timeout_ms: 5000,
        },
        Some(&mut ed_grid),
    )?;
    match wait_resp {
        Message::TerminalWaitResponse {
            status: WaitStatus::Exited {
                exit_code: Some(0), ..
            },
            ..
        } => {}
        other => return Err(format!("editor did not exit cleanly: {other:?}")),
    }

    let saved = fs::read_to_string(&edited_file)
        .map_err(|e| format!("editor did not save {}: {e}", edited_file.display()))?;
    if !saved.contains("Hello HexoMux café 漢字")
        || !saved.contains("Edit_OK")
        || !saved.contains("Pasted line 🚀")
    {
        return Err(format!("unexpected saved editor file content: {saved:?}"));
    }

    client.close_terminal(shell_ref)?;
    client.close_terminal(paste_ref)?;
    client.close_terminal(ed_ref)?;
    daemon.stop_gracefully()?;
    Ok(format!(
        "interactive shell (UTF-8, Ctrl-C, sanitized bracketed paste) + real {editor_label} edit/save verified"
    ))
}

fn check_interactive_ownership_and_observer_rejection(
    cfg: &OracleConfig,
) -> Result<String, String> {
    let ws = TempWorkspace::new("ownership")?;
    let sock = ws.path("hexomux.sock");
    let manifest = ws.path("manifest.json");
    let mut daemon = ExternalDaemon::start(&cfg.daemon_bin, &sock, &manifest)?;

    let log1 = ws.path("t1.log");
    let log2 = ws.path("t2.log");
    let mk_logger = |p: &Path| {
        format!(
            "stty -echo 2>/dev/null; printf 'LOG_READY\\n'; while IFS= read -r line; do printf '%s\\n' \"$line\" >> '{}'; printf 'GOT:%s\\n' \"$line\"; done",
            p.display()
        )
    };

    let mut owner_a =
        OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;
    let mut obs_b =
        OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;
    let mut obs_c =
        OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;
    let mut contender_d =
        OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;
    let mut unsub_e =
        OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;
    let mut owner_f =
        OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;

    let t1 = match owner_a.rpc(
        &Message::TerminalCreate {
            cols: 60,
            rows: 16,
            argv: vec!["/bin/sh".into(), "-c".into(), mk_logger(&log1)],
            cwd: Some(ws.root.to_string_lossy().into_owned()),
            env: Vec::new(),
        },
        None,
    )? {
        Message::TerminalCreateResponse { info } => info.terminal_ref,
        other => return Err(format!("expected t1 create resp, got {other:?}")),
    };
    let t2 = match owner_f.rpc(
        &Message::TerminalCreate {
            cols: 60,
            rows: 16,
            argv: vec!["/bin/sh".into(), "-c".into(), mk_logger(&log2)],
            cwd: Some(ws.root.to_string_lossy().into_owned()),
            env: Vec::new(),
        },
        None,
    )? {
        Message::TerminalCreateResponse { info } => info.terminal_ref,
        other => return Err(format!("expected t2 create resp, got {other:?}")),
    };

    // Owner A subscribes interactively to T1
    let mut grid_a = WireGrid::default();
    match owner_a.rpc(
        &Message::Subscribe {
            terminal_id: t1.terminal_id,
            incarnation: Some(t1.incarnation),
            priority: SubscriptionPriority::High,
            max_fps: 60,
            flags: SubscribeFlags(SubscribeFlags::REQUEST_INITIAL_SNAPSHOT),
        },
        Some(&mut grid_a),
    )? {
        Message::SubscribeResponse {
            priority: SubscriptionPriority::High,
            ..
        } => {}
        other => return Err(format!("expected owner A High priority, got {other:?}")),
    }
    owner_a.wait_grid(&mut grid_a, Duration::from_secs(4), |g| {
        g.contains_text("LOG_READY")
    })?;

    // Owner F subscribes interactively to T2
    let mut grid_f = WireGrid::default();
    owner_f.rpc(
        &Message::Subscribe {
            terminal_id: t2.terminal_id,
            incarnation: Some(t2.incarnation),
            priority: SubscriptionPriority::High,
            max_fps: 60,
            flags: SubscribeFlags(SubscribeFlags::REQUEST_INITIAL_SNAPSHOT),
        },
        Some(&mut grid_f),
    )?;
    owner_f.wait_grid(&mut grid_f, Duration::from_secs(4), |g| {
        g.contains_text("LOG_READY")
    })?;

    // Observer B: explicit READ_ONLY flag with High FPS
    let mut grid_b = WireGrid::default();
    obs_b.rpc(
        &Message::Subscribe {
            terminal_id: t1.terminal_id,
            incarnation: Some(t1.incarnation),
            priority: SubscriptionPriority::High,
            max_fps: 60,
            flags: SubscribeFlags(
                SubscribeFlags::REQUEST_INITIAL_SNAPSHOT | SubscribeFlags::READ_ONLY,
            ),
        },
        Some(&mut grid_b),
    )?;
    obs_b.wait_grid(&mut grid_b, Duration::from_secs(4), |g| {
        g.contains_text("LOG_READY")
    })?;

    // Observer C: Normal priority (non-owner observer)
    let mut grid_c = WireGrid::default();
    obs_c.rpc(
        &Message::Subscribe {
            terminal_id: t1.terminal_id,
            incarnation: Some(t1.incarnation),
            priority: SubscriptionPriority::Normal,
            max_fps: 30,
            flags: SubscribeFlags(SubscribeFlags::REQUEST_INITIAL_SNAPSHOT),
        },
        Some(&mut grid_c),
    )?;

    // Contender D requests High while A owns T1 -> MUST be downgraded to observer (Normal)!
    let mut grid_d = WireGrid::default();
    match contender_d.rpc(
        &Message::Subscribe {
            terminal_id: t1.terminal_id,
            incarnation: Some(t1.incarnation),
            priority: SubscriptionPriority::High,
            max_fps: 60,
            flags: SubscribeFlags(SubscribeFlags::REQUEST_INITIAL_SNAPSHOT),
        },
        Some(&mut grid_d),
    )? {
        Message::SubscribeResponse {
            priority: SubscriptionPriority::Normal,
            ..
        } => {}
        other => {
            return Err(format!(
                "expected contender D to be downgraded to Normal observer, got {other:?}"
            ))
        }
    }

    // All non-owners (B, C, D, unsubscribed E) MUST be rejected with ErrorCode::ReadOnly
    for (label, peer) in [
        ("obs_b", &mut obs_b),
        ("obs_c", &mut obs_c),
        ("contender_d", &mut contender_d),
        ("unsub_e", &mut unsub_e),
    ] {
        for msg in [
            Message::InputText {
                terminal_ref: t1,
                text: format!("REJECT_{label}\n"),
            },
            Message::InputKey {
                terminal_ref: t1,
                key: KeyCode::Enter,
                modifiers: Modifiers::NONE,
                event_kind: KeyEventKind::Press,
            },
            Message::InputPaste {
                terminal_ref: t1,
                data: format!("PASTE_{label}\n").into_bytes(),
            },
            Message::InputRaw {
                terminal_ref: t1,
                bytes: format!("RAW_{label}\n").into_bytes(),
            },
            Message::Resize {
                terminal_ref: t1,
                cols: 99,
                rows: 33,
                cell_width_px: 0,
                cell_height_px: 0,
            },
        ] {
            let code = peer.rpc_expect_error(&msg)?;
            if code != ErrorCode::ReadOnly {
                return Err(format!(
                    "{label} expected ErrorCode::ReadOnly for {:?}, got {code:?}",
                    msg.opcode()
                ));
            }
        }
    }

    // Active owners A (T1) and F (T2) deliver cleanly with zero cross-terminal leakage
    owner_a.rpc(
        &Message::InputText {
            terminal_ref: t1,
            text: "OWNER_A_T1\n".into(),
        },
        Some(&mut grid_a),
    )?;
    owner_f.rpc(
        &Message::InputText {
            terminal_ref: t2,
            text: "OWNER_F_T2\n".into(),
        },
        Some(&mut grid_f),
    )?;
    owner_a.wait_grid(&mut grid_a, Duration::from_secs(3), |g| {
        g.contains_text("GOT:OWNER_A_T1")
    })?;
    obs_b.wait_grid(&mut grid_b, Duration::from_secs(3), |g| {
        g.contains_text("GOT:OWNER_A_T1")
    })?;
    owner_f.wait_grid(&mut grid_f, Duration::from_secs(3), |g| {
        g.contains_text("GOT:OWNER_F_T2")
    })?;

    let t1_bytes = fs::read_to_string(&log1).unwrap_or_default();
    let t2_bytes = fs::read_to_string(&log2).unwrap_or_default();
    if t1_bytes.trim() != "OWNER_A_T1" {
        return Err(format!(
            "T1 received unexpected/observer/cross-terminal input: {t1_bytes:?}"
        ));
    }
    if t2_bytes.trim() != "OWNER_F_T2" {
        return Err(format!(
            "T2 received unexpected/cross-terminal input: {t2_bytes:?}"
        ));
    }

    // Abruptly disconnect Owner A -> observer B MUST still remain ReadOnly (never auto-promoted!)
    drop(owner_a);
    std::thread::sleep(Duration::from_millis(120));
    let still_ro = obs_b.rpc_expect_error(&Message::InputText {
        terminal_ref: t1,
        text: "STILL_BLOCKED\n".into(),
    })?;
    if still_ro != ErrorCode::ReadOnly {
        return Err(format!(
            "observer B was not kept ReadOnly after owner disconnect: {still_ro:?}"
        ));
    }
    let still_ro_resize = obs_b.rpc_expect_error(&Message::Resize {
        terminal_ref: t1,
        cols: 70,
        rows: 20,
        cell_width_px: 0,
        cell_height_px: 0,
    })?;
    if still_ro_resize != ErrorCode::ReadOnly {
        return Err(format!(
            "observer B resize not rejected after owner disconnect: {still_ro_resize:?}"
        ));
    }

    // Fresh reconnect acquires ownership with ZERO implicit input replay
    let mut owner_a2 =
        OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;
    let mut grid_a2 = WireGrid::default();
    match owner_a2.rpc(
        &Message::Subscribe {
            terminal_id: t1.terminal_id,
            incarnation: Some(t1.incarnation),
            priority: SubscriptionPriority::High,
            max_fps: 60,
            flags: SubscribeFlags(SubscribeFlags::REQUEST_INITIAL_SNAPSHOT),
        },
        Some(&mut grid_a2),
    )? {
        Message::SubscribeResponse {
            priority: SubscriptionPriority::High,
            ..
        } => {}
        other => return Err(format!("expected reconnected owner High, got {other:?}")),
    }
    std::thread::sleep(Duration::from_millis(120));
    let t1_after_reconnect = fs::read_to_string(&log1).unwrap_or_default();
    if t1_after_reconnect.trim() != "OWNER_A_T1" {
        return Err(format!(
            "unexpected implicit input replay on reconnect: {t1_after_reconnect:?}"
        ));
    }

    owner_a2.rpc(
        &Message::InputText {
            terminal_ref: t1,
            text: "OWNER_A2_OK\n".into(),
        },
        Some(&mut grid_a2),
    )?;
    owner_a2.wait_grid(&mut grid_a2, Duration::from_secs(3), |g| {
        g.contains_text("GOT:OWNER_A2_OK")
    })?;

    owner_a2.close_terminal(t1)?;
    owner_f.close_terminal(t2)?;
    daemon.stop_gracefully()?;
    Ok("single owner + 3 observers + unsub rejection, zero cross-terminal leak, and zero reconnect replay verified".into())
}

fn check_stale_incarnation_respawn_and_close_races(cfg: &OracleConfig) -> Result<String, String> {
    let ws = TempWorkspace::new("stale_races")?;
    let sock = ws.path("hexomux.sock");
    let manifest = ws.path("manifest.json");
    let mut daemon = ExternalDaemon::start(&cfg.daemon_bin, &sock, &manifest)?;

    let mut client =
        OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;

    // 1. Exited terminal rejects all INPUT_* and RESIZE with ErrorCode::TerminalExited
    let exited_ref = match client.rpc(
        &Message::TerminalCreate {
            cols: 60,
            rows: 16,
            argv: vec!["/bin/sh".into(), "-c".into(), "exit 0".into()],
            cwd: Some(ws.root.to_string_lossy().into_owned()),
            env: Vec::new(),
        },
        None,
    )? {
        Message::TerminalCreateResponse { info } => info.terminal_ref,
        other => return Err(format!("expected create resp, got {other:?}")),
    };
    client.rpc(
        &Message::Subscribe {
            terminal_id: exited_ref.terminal_id,
            incarnation: Some(exited_ref.incarnation),
            priority: SubscriptionPriority::High,
            max_fps: 60,
            flags: SubscribeFlags(SubscribeFlags::REQUEST_INITIAL_SNAPSHOT),
        },
        None,
    )?;
    client.rpc(
        &Message::TerminalWait {
            terminal_ref: exited_ref,
            timeout_ms: 4000,
        },
        None,
    )?;
    for msg in [
        Message::InputText {
            terminal_ref: exited_ref,
            text: "nope\n".into(),
        },
        Message::InputKey {
            terminal_ref: exited_ref,
            key: KeyCode::Enter,
            modifiers: Modifiers::NONE,
            event_kind: KeyEventKind::Press,
        },
        Message::InputPaste {
            terminal_ref: exited_ref,
            data: b"nope".to_vec(),
        },
        Message::InputRaw {
            terminal_ref: exited_ref,
            bytes: b"nope".to_vec(),
        },
        Message::Resize {
            terminal_ref: exited_ref,
            cols: 80,
            rows: 24,
            cell_width_px: 0,
            cell_height_px: 0,
        },
    ] {
        let code = client.rpc_expect_error(&msg)?;
        if code != ErrorCode::TerminalExited {
            return Err(format!(
                "expected TerminalExited for {:?} on exited terminal, got {code:?}",
                msg.opcode()
            ));
        }
    }
    client.close_terminal(exited_ref)?;

    // 2. Concurrent respawn race: spam stale incarnation inputs while respawning across 4 incarnations
    let mk_inc_cmd = |log_path: &Path, inc_num: u64| {
        format!(
            "stty -echo 2>/dev/null; printf 'INC_{inc_num}_READY\\n'; while IFS= read -r line; do printf '%s\\n' \"$line\" >> '{}'; done",
            log_path.display()
        )
    };
    let inc1_log = ws.path("inc_1.log");
    let mut cur_ref = match client.rpc(
        &Message::TerminalCreate {
            cols: 60,
            rows: 16,
            argv: vec!["/bin/sh".into(), "-c".into(), mk_inc_cmd(&inc1_log, 1)],
            cwd: Some(ws.root.to_string_lossy().into_owned()),
            env: Vec::new(),
        },
        None,
    )? {
        Message::TerminalCreateResponse { info } => info.terminal_ref,
        other => return Err(format!("expected respawn base create, got {other:?}")),
    };

    let mut total_stale_rejected = 0usize;
    for next_inc in 2..=5u64 {
        let old_ref = cur_ref;
        let sock_clone = sock.clone();
        let stop_spam = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_clone = std::sync::Arc::clone(&stop_spam);

        // Background spammer sends detached InputText tagged strictly with old_ref
        let spammer = std::thread::spawn(move || -> Result<usize, String> {
            let mut conn = OracleConn::connect(
                &sock_clone,
                Capabilities::ALL_V1,
                DEFAULT_MAX_FRAME_PAYLOAD_LEN,
            )?;
            let mut rejected = 0usize;
            while !stop_clone.load(std::sync::atomic::Ordering::Relaxed) {
                let req_id = conn.alloc_id();
                conn.conn
                    .send_message(
                        req_id,
                        &Message::InputText {
                            terminal_ref: old_ref,
                            text: format!("STALE_INC_{}\n", old_ref.incarnation.0),
                        },
                    )
                    .map_err(|e| e.to_string())?;
                loop {
                    let (rid, msg) = conn.conn.recv_message().map_err(|e| e.to_string())?;
                    if rid != req_id {
                        continue;
                    }
                    match msg {
                        Message::Ok => break,
                        Message::Error {
                            code: ErrorCode::IncarnationMismatch,
                            ..
                        } => {
                            rejected += 1;
                            break;
                        }
                        Message::Error {
                            code: ErrorCode::TerminalExited,
                            ..
                        } => break,
                        other => {
                            return Err(format!("unexpected spammer response: {other:?}"));
                        }
                    }
                }
            }
            Ok(rejected)
        });

        std::thread::sleep(Duration::from_millis(20));
        let next_log = ws.path(&format!("inc_{next_inc}.log"));
        let new_info = match client.rpc(
            &Message::TerminalRespawn {
                terminal_ref: old_ref,
                argv: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    mk_inc_cmd(&next_log, next_inc),
                ],
                cwd: Some(ws.root.to_string_lossy().into_owned()),
                env: Vec::new(),
            },
            None,
        )? {
            Message::TerminalRespawnResponse { info } => info,
            other => return Err(format!("expected respawn resp, got {other:?}")),
        };
        if new_info.terminal_ref.incarnation != Incarnation(next_inc) {
            return Err(format!(
                "unexpected incarnation: {:?}",
                new_info.terminal_ref
            ));
        }

        // Let spammer keep firing stale requests briefly after respawn
        std::thread::sleep(Duration::from_millis(40));
        stop_spam.store(true, std::sync::atomic::Ordering::SeqCst);
        let rejected = spammer
            .join()
            .map_err(|_| "spammer thread panicked".to_string())??;
        total_stale_rejected += rejected;

        // Explicit post-respawn checks on ALL input/resize opcodes with old_ref
        for msg in [
            Message::InputText {
                terminal_ref: old_ref,
                text: "LATE_STALE\n".into(),
            },
            Message::InputKey {
                terminal_ref: old_ref,
                key: KeyCode::Enter,
                modifiers: Modifiers::NONE,
                event_kind: KeyEventKind::Press,
            },
            Message::InputPaste {
                terminal_ref: old_ref,
                data: b"LATE_PASTE".to_vec(),
            },
            Message::InputRaw {
                terminal_ref: old_ref,
                bytes: b"LATE_RAW".to_vec(),
            },
            Message::Resize {
                terminal_ref: old_ref,
                cols: 90,
                rows: 30,
                cell_width_px: 0,
                cell_height_px: 0,
            },
        ] {
            let code = client.rpc_expect_error(&msg)?;
            if code != ErrorCode::IncarnationMismatch {
                return Err(format!(
                    "expected IncarnationMismatch on stale {:?}, got {code:?}",
                    msg.opcode()
                ));
            }
        }

        // Wait briefly and verify ZERO stale bytes ever landed in the new incarnation!
        std::thread::sleep(Duration::from_millis(60));
        if let Ok(leaked) = fs::read_to_string(&next_log) {
            if !leaked.is_empty() {
                return Err(format!(
                    "VIOLATION: stale bytes leaked into incarnation {next_inc}: {leaked:?}"
                ));
            }
        }
        cur_ref = new_info.terminal_ref;
    }

    // 3. Concurrent close race: spam input while closing terminal -> TerminalNotFound, zero panic/hang
    let close_ref = cur_ref;
    let sock_clone = sock.clone();
    let stop_close = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_close_clone = std::sync::Arc::clone(&stop_close);
    let close_spammer = std::thread::spawn(move || -> Result<usize, String> {
        let mut conn = OracleConn::connect(
            &sock_clone,
            Capabilities::ALL_V1,
            DEFAULT_MAX_FRAME_PAYLOAD_LEN,
        )?;
        let mut not_found = 0usize;
        while !stop_close_clone.load(std::sync::atomic::Ordering::Relaxed) {
            let req_id = conn.alloc_id();
            conn.conn
                .send_message(
                    req_id,
                    &Message::InputText {
                        terminal_ref: close_ref,
                        text: "CLOSE_RACE\n".into(),
                    },
                )
                .map_err(|e| e.to_string())?;
            loop {
                let (rid, msg) = conn.conn.recv_message().map_err(|e| e.to_string())?;
                if rid != req_id {
                    continue;
                }
                match msg {
                    Message::Ok => break,
                    Message::Error {
                        code: ErrorCode::TerminalNotFound | ErrorCode::TerminalExited,
                        ..
                    } => {
                        not_found += 1;
                        break;
                    }
                    other => {
                        return Err(format!("unexpected close-race response: {other:?}"));
                    }
                }
            }
        }
        Ok(not_found)
    });

    std::thread::sleep(Duration::from_millis(15));
    client.close_terminal(close_ref)?;
    std::thread::sleep(Duration::from_millis(40));
    stop_close.store(true, std::sync::atomic::Ordering::SeqCst);
    let close_rejected = close_spammer
        .join()
        .map_err(|_| "close spammer panicked".to_string())??;

    // Post-close input & resize must cleanly return TerminalNotFound
    let after_close = client.rpc_expect_error(&Message::InputText {
        terminal_ref: close_ref,
        text: "AFTER_CLOSE\n".into(),
    })?;
    if after_close != ErrorCode::TerminalNotFound {
        return Err(format!(
            "expected TerminalNotFound after close, got {after_close:?}"
        ));
    }

    // Daemon remains healthy
    let pong = client.rpc(
        &Message::Ping {
            nonce: 123,
            timestamp_us: 0,
        },
        None,
    )?;
    if !matches!(pong, Message::Pong { nonce: 123, .. }) {
        return Err(format!("daemon unhealthy after close race: {pong:?}"));
    }

    daemon.stop_gracefully()?;
    Ok(format!(
        "exited rejection + 4 respawn races (stale_rejected={total_stale_rejected}, zero leak) + close race (rejected={close_rejected}) verified"
    ))
}

fn check_safe_resize_propagation_to_all_viewers(cfg: &OracleConfig) -> Result<String, String> {
    let ws = TempWorkspace::new("safe_resize")?;
    let sock = ws.path("hexomux.sock");
    let manifest = ws.path("manifest.json");
    let mut daemon = ExternalDaemon::start(&cfg.daemon_bin, &sock, &manifest)?;

    let size_file = ws.path("pty_size.txt");
    let winch_script = format!(
        "trap 'stty size > \"{}\"; printf \"SIZE:%s\\r\\n\" \"$(stty size)\"' WINCH; stty size > \"{}\"; printf \"INIT:%s\\r\\n\" \"$(stty size)\"; while :; do sleep 5 & wait; done",
        size_file.display(),
        size_file.display()
    );

    let mut owner_a =
        OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;
    let mut obs_b =
        OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;
    let mut obs_c =
        OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;

    let tref = match owner_a.rpc(
        &Message::TerminalCreate {
            cols: 60,
            rows: 16,
            argv: vec!["/bin/sh".into(), "-c".into(), winch_script],
            cwd: Some(ws.root.to_string_lossy().into_owned()),
            env: Vec::new(),
        },
        None,
    )? {
        Message::TerminalCreateResponse { info } => info.terminal_ref,
        other => return Err(format!("expected create resp, got {other:?}")),
    };

    let mut grid_a = WireGrid::default();
    let mut grid_b = WireGrid::default();
    let mut grid_c = WireGrid::default();

    owner_a.rpc(
        &Message::Subscribe {
            terminal_id: tref.terminal_id,
            incarnation: Some(tref.incarnation),
            priority: SubscriptionPriority::High,
            max_fps: 60,
            flags: SubscribeFlags(SubscribeFlags::REQUEST_INITIAL_SNAPSHOT),
        },
        Some(&mut grid_a),
    )?;
    obs_b.rpc(
        &Message::Subscribe {
            terminal_id: tref.terminal_id,
            incarnation: Some(tref.incarnation),
            priority: SubscriptionPriority::High,
            max_fps: 60,
            flags: SubscribeFlags(
                SubscribeFlags::REQUEST_INITIAL_SNAPSHOT | SubscribeFlags::READ_ONLY,
            ),
        },
        Some(&mut grid_b),
    )?;
    obs_c.rpc(
        &Message::Subscribe {
            terminal_id: tref.terminal_id,
            incarnation: Some(tref.incarnation),
            priority: SubscriptionPriority::Low,
            max_fps: 10,
            flags: SubscribeFlags(SubscribeFlags::REQUEST_INITIAL_SNAPSHOT),
        },
        Some(&mut grid_c),
    )?;

    owner_a.wait_grid(&mut grid_a, Duration::from_secs(4), |g| {
        g.contains_text("INIT:16 60")
    })?;
    obs_b.wait_grid(&mut grid_b, Duration::from_secs(4), |g| {
        g.contains_text("INIT:16 60")
    })?;
    obs_c.wait_grid(&mut grid_c, Duration::from_secs(4), |g| {
        g.contains_text("INIT:16 60")
    })?;

    // Observers B & C MUST NOT be able to resize the terminal
    for (name, obs) in [("obs_b", &mut obs_b), ("obs_c", &mut obs_c)] {
        let code = obs.rpc_expect_error(&Message::Resize {
            terminal_ref: tref,
            cols: 111,
            rows: 33,
            cell_width_px: 0,
            cell_height_px: 0,
        })?;
        if code != ErrorCode::ReadOnly {
            return Err(format!("{name} resize expected ReadOnly, got {code:?}"));
        }
    }
    let still_init = fs::read_to_string(&size_file).unwrap_or_default();
    if still_init.trim() != "16 60" {
        return Err(format!("observer resize altered PTY size: {still_init:?}"));
    }

    // Owner A resizes 60x16 -> 104x34 -> propagates atomic snapshot to A, B, and low-FPS C!
    let snap_a0 = grid_a.snapshots_received;
    let snap_b0 = grid_b.snapshots_received;
    let snap_c0 = grid_c.snapshots_received;
    owner_a.rpc(
        &Message::Resize {
            terminal_ref: tref,
            cols: 104,
            rows: 34,
            cell_width_px: 0,
            cell_height_px: 0,
        },
        Some(&mut grid_a),
    )?;
    owner_a.wait_grid(&mut grid_a, Duration::from_secs(4), |g| {
        g.cols == 104
            && g.rows == 34
            && g.snapshots_received > snap_a0
            && g.contains_text("SIZE:34 104")
    })?;
    obs_b.wait_grid(&mut grid_b, Duration::from_secs(4), |g| {
        g.cols == 104
            && g.rows == 34
            && g.snapshots_received > snap_b0
            && g.contains_text("SIZE:34 104")
    })?;
    obs_c.wait_grid(&mut grid_c, Duration::from_secs(4), |g| {
        g.cols == 104
            && g.rows == 34
            && g.snapshots_received > snap_c0
            && g.contains_text("SIZE:34 104")
    })?;

    // Owner A shrinks 104x34 -> 50x14 -> propagates cleanly to all 3 viewers
    owner_a.rpc(
        &Message::Resize {
            terminal_ref: tref,
            cols: 50,
            rows: 14,
            cell_width_px: 0,
            cell_height_px: 0,
        },
        Some(&mut grid_a),
    )?;
    owner_a.wait_grid(&mut grid_a, Duration::from_secs(4), |g| {
        g.cols == 50 && g.rows == 14 && g.contains_text("SIZE:14 50")
    })?;
    obs_b.wait_grid(&mut grid_b, Duration::from_secs(4), |g| {
        g.cols == 50 && g.rows == 14 && g.contains_text("SIZE:14 50")
    })?;
    obs_c.wait_grid(&mut grid_c, Duration::from_secs(4), |g| {
        g.cols == 50 && g.rows == 14 && g.contains_text("SIZE:14 50")
    })?;

    owner_a.close_terminal(tref)?;
    daemon.stop_gracefully()?;
    Ok("observer resizes rejected (ReadOnly); owner resize 60x16->104x34->50x14 + SIGWINCH propagated to all 3 viewers".into())
}

fn check_programmatic_cli_send_capture_wait_while_sibling_focused(
    cfg: &OracleConfig,
) -> Result<String, String> {
    let ws = TempWorkspace::new("cli_prog")?;
    let sock = ws.path("hexomux.sock");
    let manifest = ws.path("manifest.json");
    let focus_log = ws.path("focus.log");
    let mut daemon = ExternalDaemon::start(&cfg.daemon_bin, &sock, &manifest)?;

    let run_cli = |args: &[&str]| -> Result<String, String> {
        let out = Command::new(&cfg.cli_bin)
            .arg("--socket")
            .arg(&sock)
            .args(args)
            .output()
            .map_err(|e| format!("failed to run hexomux {:?}: {e}", args))?;
        if !out.status.success() {
            return Err(format!(
                "hexomux {:?} failed ({}): {}",
                args,
                out.status,
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let run_cli_expect_fail = |args: &[&str]| -> Result<String, String> {
        let out = Command::new(&cfg.cli_bin)
            .arg("--socket")
            .arg(&sock)
            .args(args)
            .output()
            .map_err(|e| format!("failed to run hexomux {:?}: {e}", args))?;
        if out.status.success() {
            return Err(format!(
                "expected hexomux {:?} to fail, but it succeeded",
                args
            ));
        }
        Ok(String::from_utf8_lossy(&out.stderr).into_owned())
    };

    // 1. Create T_FOCUS (focused terminal), T_DETACHED (programmatic target), T_FLOOD (noisy sibling)
    let focus_cmd = format!(
        "stty -echo 2>/dev/null; printf 'FOCUS_LIVE\\n'; while IFS= read -r line; do printf '%s\\n' \"$line\" >> '{}'; done",
        focus_log.display()
    );
    let t_focus_json: serde_json::Value = serde_json::from_str(&run_cli(&[
        "create", "--cols", "80", "--rows", "24", "--json", "--", "/bin/sh", "-c", &focus_cmd,
    ])?)
    .map_err(|e| e.to_string())?;
    let t_focus = t_focus_json["terminal_id"]
        .as_u64()
        .ok_or("missing focus tid")?
        .to_string();

    let t_det_json: serde_json::Value = serde_json::from_str(&run_cli(&[
        "create",
        "--cols",
        "80",
        "--rows",
        "24",
        "--env",
        "PS1=DET$ ",
        "--json",
        "--",
        "/bin/sh",
        "-i",
    ])?)
    .map_err(|e| e.to_string())?;
    let t_det = t_det_json["terminal_id"]
        .as_u64()
        .ok_or("missing detached tid")?
        .to_string();

    let flood_cmd = "i=0; while :; do i=$((i+1)); printf '\\033[38;2;255;120;40mFLOOD_%06d\\033[0m\\r\\n' \"$i\"; done";
    let t_flood_json: serde_json::Value = serde_json::from_str(&run_cli(&[
        "create", "--cols", "80", "--rows", "24", "--json", "--", "/bin/sh", "-c", flood_cmd,
    ])?)
    .map_err(|e| e.to_string())?;
    let t_flood = t_flood_json["terminal_id"]
        .as_u64()
        .ok_or("missing flood tid")?
        .to_string();

    // 2. Keep T_FOCUS interactively attached + attach a read-only observer simultaneously!
    let mut focus_attach = Command::new(&cfg.cli_bin)
        .arg("--socket")
        .arg(&sock)
        .args(["attach", &t_focus])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn focus attach: {e}"))?;

    let attach_dir = sock.parent().unwrap_or(&ws.root).join("attached");
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if fs::read_dir(&attach_dir)
            .ok()
            .and_then(|mut it| it.next())
            .is_some()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    let mut focus_obs = Command::new(&cfg.cli_bin)
        .arg("--socket")
        .arg(&sock)
        .args(["attach", "--read-only", &t_focus])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn focus observer: {e}"))?;

    // A second interactive attach to T_FOCUS MUST fail cleanly!
    let second_attach_err = run_cli_expect_fail(&["attach", &t_focus])?;
    if !second_attach_err.contains("ReadOnly") && !second_attach_err.contains("interactive owner") {
        return Err(format!(
            "unexpected error on second interactive attach: {second_attach_err}"
        ));
    }

    // `hexomux send` against interactively focused T_FOCUS MUST fail with ReadOnly (zero bytes leaked!)
    let bad_send_err = run_cli_expect_fail(&["send", &t_focus, "UNAUTHORIZED", "--enter"])?;
    if !bad_send_err.contains("ReadOnly") {
        return Err(format!(
            "expected ReadOnly on send to focused terminal, got: {bad_send_err}"
        ));
    }

    // `hexomux capture` against interactively focused T_FOCUS MUST succeed as a read-only observer!
    run_cli(&[
        "wait",
        &t_focus,
        "--text",
        "FOCUS_LIVE",
        "--timeout-ms",
        "4000",
    ])?;
    let focus_cap = run_cli(&["capture", &t_focus])?;
    if !focus_cap.contains("FOCUS_LIVE") {
        return Err(format!(
            "capture of focused terminal missing text: {focus_cap:?}"
        ));
    }

    // 3. While T_FOCUS stays interactively owned and T_FLOOD floods continuously, drive T_DETACHED!
    run_cli(&["wait", &t_det, "--text", "DET$", "--timeout-ms", "4000"])?;
    run_cli(&[
        "send",
        &t_det,
        "printf 'CLI_UTF8:%s\\n' 'café 漢字 🚀'",
        "--enter",
    ])?;
    let wait_text_json: serde_json::Value = serde_json::from_str(&run_cli(&[
        "wait",
        &t_det,
        "--text",
        "CLI_UTF8:café 漢字 🚀",
        "--timeout-ms",
        "5000",
        "--json",
    ])?)
    .map_err(|e| e.to_string())?;
    if wait_text_json["status"].as_str() != Some("matched") {
        return Err(format!(
            "expected wait --text matched, got {wait_text_json}"
        ));
    }

    let cap_json: serde_json::Value =
        serde_json::from_str(&run_cli(&["capture", &t_det, "--json"])?)
            .map_err(|e| e.to_string())?;
    if !cap_json["text"]
        .as_str()
        .unwrap_or("")
        .contains("CLI_UTF8:café 漢字 🚀")
        || cap_json["cols"].as_u64() != Some(80)
        || cap_json["rows"].as_u64() != Some(24)
    {
        return Err(format!("unexpected capture --json output: {cap_json}"));
    }

    // Programmatic --key ctrl-c interrupts a sleep in detached terminal
    run_cli(&["send", &t_det, "sleep 30", "--enter"])?;
    std::thread::sleep(Duration::from_millis(100));
    run_cli(&["send", &t_det, "--key", "ctrl-c"])?;
    run_cli(&["send", &t_det, "echo DET_CTRLC_OK", "--enter"])?;
    run_cli(&[
        "wait",
        &t_det,
        "--text",
        "DET_CTRLC_OK",
        "--timeout-ms",
        "4000",
    ])?;

    // Stale incarnation on `hexomux send` fails cleanly
    let stale_err =
        run_cli_expect_fail(&["send", &t_det, "--incarnation", "999", "NOPE", "--enter"])?;
    if !stale_err.contains("IncarnationMismatch") {
        return Err(format!(
            "expected IncarnationMismatch on stale CLI send, got: {stale_err}"
        ));
    }

    // Exit detached terminal with code 7 and verify `hexomux wait`
    run_cli(&["send", &t_det, "exit 7", "--enter"])?;
    let wait_exit: serde_json::Value = serde_json::from_str(&run_cli(&[
        "wait",
        &t_det,
        "--timeout-ms",
        "5000",
        "--json",
    ])?)
    .map_err(|e| e.to_string())?;
    if wait_exit["status"].as_str() != Some("exited") || wait_exit["exit_code"].as_i64() != Some(7)
    {
        return Err(format!("expected exit_code=7, got {wait_exit}"));
    }

    // Confirm ZERO unauthorized bytes ever landed in T_FOCUS while it stayed interactively focused!
    if let Ok(leaked) = fs::read_to_string(&focus_log) {
        if !leaked.is_empty() {
            return Err(format!(
                "unauthorized bytes reached focused T_FOCUS: {leaked:?}"
            ));
        }
    }

    // Confirm focus_attach and focus_obs are still alive, then detach cleanly
    if !matches!(focus_attach.try_wait(), Ok(None)) {
        return Err("interactive attach on T_FOCUS exited unexpectedly".into());
    }
    if !matches!(focus_obs.try_wait(), Ok(None)) {
        return Err("read-only observer on T_FOCUS exited unexpectedly".into());
    }
    run_cli(&["detach", &t_focus])?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let a_done = matches!(focus_attach.try_wait(), Ok(Some(_)));
        let b_done = matches!(focus_obs.try_wait(), Ok(Some(_)));
        if a_done && b_done {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = focus_attach.kill();
    let _ = focus_attach.wait();
    let _ = focus_obs.kill();
    let _ = focus_obs.wait();

    run_cli(&["close", &t_focus, "--force"])?;
    run_cli(&["close", &t_det, "--force"])?;
    run_cli(&["close", &t_flood, "--force"])?;
    daemon.stop_gracefully()?;
    Ok(
        "CLI send/capture/wait against detached terminal while sibling focused + flooding verified"
            .into(),
    )
}

fn oracle_row_text(row: &GridRow) -> String {
    let mut s = String::new();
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
    s.trim_end().to_owned()
}

fn check_paged_scrollback_anchors_truncation_alt_screen_reflow(
    cfg: &OracleConfig,
) -> Result<String, String> {
    let ws = TempWorkspace::new("scrollback")?;
    let sock = ws.path("hexomux.sock");
    let manifest = ws.path("manifest.json");
    let mut daemon = ExternalDaemon::start_with_args(
        &cfg.daemon_bin,
        &sock,
        &manifest,
        &[
            "--max-scrollback-lines",
            "60",
            "--max-scrollback-bytes",
            "32768",
        ],
    )?;

    let mut client =
        OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;
    let (tref, mut grid) = client.create_driver_terminal(24, 6, &ws.root)?;

    // 1. Emit 36 lines with wide CJK, emoji grapheme, and soft-wrapped line
    let mut phase1 = String::new();
    for i in 0..30 {
        phase1.push_str(&format!("SB-{i:03}\r\n"));
    }
    phase1.push_str("WRAP-0123456789ABCDEFGHIJKLMN\r\n");
    phase1.push_str("UNI 漢字 e\u{0301} \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\r\n");
    phase1.push_str("PHASE1_END\r\n");
    let p1_file = ws.write_bytes("p1.bin", phase1.as_bytes())?;
    client.rpc(
        &Message::InputText {
            terminal_ref: tref,
            text: format!("{}\n", p1_file.display()),
        },
        Some(&mut grid),
    )?;
    client.wait_grid(&mut grid, Duration::from_secs(4), |g| {
        g.contains_text("PHASE1_END") && g.scrollback_lines >= 25
    })?;
    // Verify normal redraws NEVER transmit scrollback rows (grid rows == viewport rows == 6)
    if grid.rows_data.len() != 6 {
        return Err(format!(
            "normal redraw must only contain viewport rows (6), got {}",
            grid.rows_data.len()
        ));
    }

    // 2. Page 1 from bottom (limit 8)
    let page1 = client.rpc(
        &Message::ScrollbackGet {
            terminal_ref: tref,
            anchor: ScrollbackAnchor::OffsetFromBottom(0),
            limit: 8,
        },
        Some(&mut grid),
    )?;
    let (epoch1, first_id1, rows1) = match page1 {
        Message::ScrollbackPage {
            history_epoch,
            first_line_id,
            rows,
            cols,
            flags,
            ..
        } => {
            if cols != 24 || rows.len() != 8 || !flags.has_more_older() {
                return Err(format!(
                    "unexpected page1: cols={cols}, len={}, flags={flags:?}",
                    rows.len()
                ));
            }
            (history_epoch, first_line_id, rows)
        }
        other => return Err(format!("expected ScrollbackPage, got {other:?}")),
    };

    // 3. Stream 10 MORE live lines while holding `first_id1`!
    let mut phase2 = String::new();
    for i in 0..10 {
        phase2.push_str(&format!("LIVE-{i:03}\r\n"));
    }
    phase2.push_str("PHASE2_END\r\n");
    let p2_file = ws.write_bytes("p2.bin", phase2.as_bytes())?;
    client.rpc(
        &Message::InputText {
            terminal_ref: tref,
            text: format!("{}\n", p2_file.display()),
        },
        Some(&mut grid),
    )?;
    client.wait_grid(&mut grid, Duration::from_secs(4), |g| {
        g.contains_text("PHASE2_END")
    })?;

    // 4. Page 2 using stable `BeforeLineId(first_id1)`: MUST be strictly contiguous with ZERO overlap/gap
    let page2 = client.rpc(
        &Message::ScrollbackGet {
            terminal_ref: tref,
            anchor: ScrollbackAnchor::BeforeLineId(first_id1),
            limit: 8,
        },
        Some(&mut grid),
    )?;
    let (first_id2, rows2) = match page2 {
        Message::ScrollbackPage {
            history_epoch,
            first_line_id,
            rows,
            ..
        } => {
            if history_epoch != epoch1 || first_line_id + (rows.len() as u64) != first_id1 {
                return Err(format!(
                    "anchor continuity failed: epoch={history_epoch} vs {epoch1}, first={first_id1}, prev={first_line_id}+{}",
                    rows.len()
                ));
            }
            (first_line_id, rows)
        }
        other => return Err(format!("expected ScrollbackPage, got {other:?}")),
    };

    // Verify all rows via FromLineId(1) contain wrapped line + CJK + grapheme and match page1/page2
    let all_page = client.rpc(
        &Message::ScrollbackGet {
            terminal_ref: tref,
            anchor: ScrollbackAnchor::FromLineId(1),
            limit: 512,
        },
        Some(&mut grid),
    )?;
    let all_rows = match all_page {
        Message::ScrollbackPage { rows, .. } => rows,
        other => return Err(format!("expected ScrollbackPage, got {other:?}")),
    };
    let idx2 = (first_id2 - 1) as usize;
    let idx1 = (first_id1 - 1) as usize;
    if all_rows[idx2..idx1] != rows2 || all_rows[idx1..idx1 + rows1.len()] != rows1 {
        return Err("stable anchor pages diverged from full scrollback range".into());
    }
    if !all_rows
        .iter()
        .any(|r| r.flags.is_wrapped() && oracle_row_text(r).starts_with("WRAP-0123456789"))
    {
        return Err("missing wrapped row in scrollback".into());
    }
    if !all_rows.iter().any(|r| {
        r.cells
            .iter()
            .any(|c| c.content == CellContent::Char('漢') && c.width == CellWidth::Wide)
            && r.cells.iter().any(|c| {
                c.content
                    == CellContent::Grapheme("\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}".into())
            })
    }) {
        return Err("missing wide CJK or emoji grapheme in scrollback".into());
    }

    // 5. Alternate screen: returns 0 rows + ALT_SCREEN_ACTIVE, preserving primary scrollback
    let alt_on = ws.write_bytes("alt_on.bin", b"\x1b[?1049h\x1b[HALT_SCREEN_MARKER")?;
    client.rpc(
        &Message::InputText {
            terminal_ref: tref,
            text: format!("{}\n", alt_on.display()),
        },
        Some(&mut grid),
    )?;
    client.wait_grid(&mut grid, Duration::from_secs(4), |g| {
        g.screen == ScreenKind::Alternate && g.contains_text("ALT_SCREEN_MARKER")
    })?;
    let alt_sb = client.rpc(
        &Message::ScrollbackGet {
            terminal_ref: tref,
            anchor: ScrollbackAnchor::OffsetFromBottom(0),
            limit: 10,
        },
        Some(&mut grid),
    )?;
    match alt_sb {
        Message::ScrollbackPage {
            total_lines,
            first_line_id,
            flags,
            rows,
            ..
        } => {
            if total_lines != 0
                || first_line_id != 0
                || !rows.is_empty()
                || !flags.is_alt_screen_active()
            {
                return Err(format!(
                    "expected empty ALT_SCREEN_ACTIVE page, got total={total_lines} len={} flags={flags:?}",
                    rows.len()
                ));
            }
        }
        other => return Err(format!("expected ScrollbackPage, got {other:?}")),
    }

    let alt_off = ws.write_bytes("alt_off.bin", b"\x1b[?1049l")?;
    client.rpc(
        &Message::InputText {
            terminal_ref: tref,
            text: format!("{}\n", alt_off.display()),
        },
        Some(&mut grid),
    )?;
    client.wait_grid(&mut grid, Duration::from_secs(4), |g| {
        g.screen == ScreenKind::Normal
    })?;
    let after_alt = client.rpc(
        &Message::ScrollbackGet {
            terminal_ref: tref,
            anchor: ScrollbackAnchor::BeforeLineId(first_id1),
            limit: 8,
        },
        Some(&mut grid),
    )?;
    if let Message::ScrollbackPage { rows, .. } = after_alt {
        if rows != rows2 {
            return Err("primary scrollback changed after alt-screen round-trip".into());
        }
    } else {
        return Err("expected ScrollbackPage after alt-screen exit".into());
    }

    // 6. Resize reflow (24 -> 12 cols): history_epoch increments & rows reflow to 12 cols
    client.rpc(
        &Message::Resize {
            terminal_ref: tref,
            cols: 12,
            rows: 6,
            cell_width_px: 8,
            cell_height_px: 16,
        },
        Some(&mut grid),
    )?;
    client.wait_grid(&mut grid, Duration::from_secs(4), |g| g.cols == 12)?;
    let reflowed = client.rpc(
        &Message::ScrollbackGet {
            terminal_ref: tref,
            anchor: ScrollbackAnchor::OffsetFromBottom(0),
            limit: 32,
        },
        Some(&mut grid),
    )?;
    match reflowed {
        Message::ScrollbackPage {
            history_epoch,
            cols,
            rows,
            ..
        } => {
            if history_epoch <= epoch1 || cols != 12 || rows.is_empty() {
                return Err(format!(
                    "expected reflow epoch>{epoch1} cols=12, got epoch={history_epoch} cols={cols} rows={}",
                    rows.len()
                ));
            }
        }
        other => return Err(format!("expected ScrollbackPage, got {other:?}")),
    }

    // 7. Bounded truncation metadata & evicted anchor detection (widen to 60 cols so burst crosses
    //    multiple libghostty-vt scrollback pages and triggers genuine page pruning)
    client.rpc(
        &Message::Resize {
            terminal_ref: tref,
            cols: 60,
            rows: 6,
            cell_width_px: 8,
            cell_height_px: 16,
        },
        Some(&mut grid),
    )?;
    client.wait_grid(&mut grid, Duration::from_secs(4), |g| g.cols == 60)?;

    let mut flood = String::new();
    for i in 0..3500 {
        flood.push_str(&format!(
            "FL-{i:04}-PADDING-0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ\r\n"
        ));
    }
    flood.push_str("FLOOD_DONE\r\n");
    let flood_file = ws.write_bytes("flood.bin", flood.as_bytes())?;
    client.rpc(
        &Message::InputText {
            terminal_ref: tref,
            text: format!("{}\n", flood_file.display()),
        },
        Some(&mut grid),
    )?;
    client.wait_grid(&mut grid, Duration::from_secs(5), |g| {
        g.contains_text("FLOOD_DONE")
    })?;
    let evicted = client.rpc(
        &Message::ScrollbackGet {
            terminal_ref: tref,
            anchor: ScrollbackAnchor::BeforeLineId(1),
            limit: 8,
        },
        Some(&mut grid),
    )?;
    match evicted {
        Message::ScrollbackPage {
            truncated_lines,
            earliest_line_id,
            flags,
            rows,
            ..
        } => {
            if truncated_lines == 0
                || earliest_line_id <= 1
                || !flags.is_history_truncated()
                || !flags.is_anchor_evicted()
                || !rows.is_empty()
            {
                return Err(format!(
                    "expected explicit truncation metadata + ANCHOR_EVICTED, got truncated={truncated_lines} earliest={earliest_line_id} flags={flags:?} len={}",
                    rows.len()
                ));
            }
        }
        other => return Err(format!("expected ScrollbackPage, got {other:?}")),
    }

    // 8. Stale incarnation rejected with IncarnationMismatch
    let stale_err = client.rpc_expect_error(&Message::ScrollbackGet {
        terminal_ref: TerminalRef {
            terminal_id: tref.terminal_id,
            incarnation: Incarnation(tref.incarnation.0 + 42),
        },
        anchor: ScrollbackAnchor::OffsetFromBottom(0),
        limit: 8,
    })?;
    if stale_err != ErrorCode::IncarnationMismatch {
        return Err(format!("expected IncarnationMismatch, got {stale_err:?}"));
    }

    client.rpc(
        &Message::TerminalClose {
            terminal_ref: tref,
            force: true,
        },
        None,
    )?;
    daemon.stop_gracefully()?;
    Ok("paged scrollback anchors, live continuity, wrap/Unicode, alt-screen, reflow, and bounded truncation verified".into())
}

fn check_ordered_events_resync_no_replay_and_extended_input(
    cfg: &OracleConfig,
) -> Result<String, String> {
    let ws = TempWorkspace::new("events-ext-input")?;
    let sock = ws.path("hexomux.sock");
    let manifest = ws.path("manifest.json");
    let mut daemon = ExternalDaemon::start(&cfg.daemon_bin, &sock, &manifest)?;

    // Negotiate MIN_FRAME_PAYLOAD_LEN (16 KiB) to ALSO exercise fragmented large paste (>160 KiB)!
    let mut client = OracleConn::connect(&sock, Capabilities::ALL_V1, MIN_FRAME_PAYLOAD_LEN)?;

    let capture_bin = ws.path("pty_stdin.bin");
    let helper_script = ws.path("pty_probe.py");
    fs::write(
        &helper_script,
        format!(
            r#"import os, sys, tty, termios, select

fd = sys.stdin.fileno()
old = termios.tcgetattr(fd)
tty.setraw(fd)
out = sys.stdout.buffer

# Emit Bell, OSC 9;4 progress, OSC 52 clipboard (c + p), OSC 8 hyperlink, mouse 1003+1006,
# focus 1004, Kitty keyboard >3u, bracketed paste 2004, then marker.
out.write(
    b"\x07"
    b"\x1b]9;4;1;33\x07"
    b"\x1b]9;4;4;66\x07"
    b"\x1b]9;4;0;0\x07"
    b"\x1b]52;c;aGV4b211eA==\x07"
    b"\x1b]52;p;cHJpbQ==\x07"
    b"\x1b]8;id=shl83;https://example.com/shl83\x1b\\HYPER\x1b]8;;\x1b\\ "
    b"\x1b[?1003h\x1b[?1006h"
    b"\x1b[?1004h"
    b"\x1b[>3u"
    b"\x1b[?2004h"
    b"PROBE_READY\r\n"
)
out.flush()

buf = bytearray()
with open({cap:?}, "wb") as f:
    while True:
        r, _, _ = select.select([fd], [], [], 10.0)
        if not r:
            break
        chunk = os.read(fd, 65536)
        if not chunk:
            break
        f.write(chunk)
        f.flush()
        buf.extend(chunk)
        if b"__STOP__" in buf:
            break
termios.tcsetattr(fd, termios.TCSADRAIN, old)
"#,
            cap = capture_bin.to_string_lossy()
        ),
    )
    .map_err(|e| e.to_string())?;

    let create_resp = client.rpc(
        &Message::TerminalCreate {
            cols: 80,
            rows: 24,
            argv: vec![
                "python3".into(),
                helper_script.to_string_lossy().into_owned(),
            ],
            cwd: Some(ws.root.to_string_lossy().into_owned()),
            env: vec![],
        },
        None,
    )?;
    let tref = match create_resp {
        Message::TerminalCreateResponse { info } => info.terminal_ref,
        other => return Err(format!("expected TerminalCreateResponse, got {other:?}")),
    };

    // Subscribe WITH INCLUDE_EVENTS
    let mut grid = WireGrid::default();
    let sub_req = client.alloc_id();
    client
        .conn
        .send_message(
            sub_req,
            &Message::Subscribe {
                terminal_id: tref.terminal_id,
                incarnation: Some(tref.incarnation),
                priority: SubscriptionPriority::High,
                max_fps: 120,
                flags: SubscribeFlags(
                    SubscribeFlags::REQUEST_INITIAL_SNAPSHOT | SubscribeFlags::INCLUDE_EVENTS,
                ),
            },
        )
        .map_err(|e| e.to_string())?;

    let mut events: Vec<(u64, TerminalEvent)> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut got_sub_resp = false;
    while Instant::now() < deadline
        && !(got_sub_resp && grid.contains_text("PROBE_READY") && events.len() >= 8)
    {
        client
            .conn
            .stream_mut()
            .set_read_timeout(Some(Duration::from_millis(200)))
            .map_err(|e| e.to_string())?;
        if let Ok((rid, msg)) = client.conn.recv_message() {
            if rid == sub_req {
                got_sub_resp = true;
            } else if let Message::TerminalEvent {
                event_seq, event, ..
            } = msg
            {
                events.push((event_seq, event));
            } else {
                grid.apply(&msg)?;
            }
        }
    }
    client
        .conn
        .stream_mut()
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;

    // Verify all expected ordered one-shot events arrived with strictly monotonic event_seq
    for pair in events.windows(2) {
        if pair[0].0 >= pair[1].0 {
            return Err(format!("non-monotonic event_seq in {events:?}"));
        }
    }
    let link_id = events
        .iter()
        .find_map(|(_, e)| match e {
            TerminalEvent::HyperlinkDefine {
                hyperlink_id,
                uri,
                id_param,
            } if uri == "https://example.com/shl83" && id_param.as_deref() == Some("shl83") => {
                Some(*hyperlink_id)
            }
            _ => None,
        })
        .ok_or_else(|| format!("missing HyperlinkDefine in {events:?}"))?;
    if !events.iter().any(|(_, e)| matches!(e, TerminalEvent::Bell))
        || !events.iter().any(|(_, e)| {
            matches!(
                e,
                TerminalEvent::ClipboardSet {
                    target: ClipboardTarget::Clipboard,
                    data
                } if data == b"hexomux"
            )
        })
        || !events.iter().any(|(_, e)| {
            matches!(
                e,
                TerminalEvent::Progress {
                    state: ProgressState::Normal,
                    percent: 33
                }
            )
        })
        || !events.iter().any(|(_, e)| {
            matches!(
                e,
                TerminalEvent::MouseModeChanged {
                    tracking: MouseTrackingMode::AnyEvent,
                    sgr_encoding: true
                }
            )
        })
    {
        return Err(format!("missing one-shot event variant in {events:?}"));
    }
    // Cell hyperlink_id parity on "HYPER" (cols 0..5 on row 0)
    for (col, cell) in grid.rows_data[0].cells.iter().enumerate().take(5) {
        if cell.style.hyperlink_id != link_id {
            return Err(format!(
                "cell col {col} hyperlink_id {} != defined {link_id}",
                cell.style.hyperlink_id
            ));
        }
    }

    // CRITICAL: RESYNC must NEVER replay any prior side effects!
    let resync_req = client.alloc_id();
    client
        .conn
        .send_message(
            resync_req,
            &Message::Resync {
                terminal_ref: tref,
                last_seen_seq: grid.frame_seq,
            },
        )
        .map_err(|e| e.to_string())?;
    let mut got_ok = false;
    let mut got_snap = false;
    let mut replayed = Vec::new();
    let r_end = Instant::now() + Duration::from_secs(2);
    while Instant::now() < r_end && !(got_ok && got_snap) {
        let (rid, msg) = client.conn.recv_message().map_err(|e| e.to_string())?;
        match (rid, msg) {
            (r, Message::Ok) if r == resync_req => got_ok = true,
            (0, m @ Message::GridSnapshot { .. }) => {
                grid.apply(&m)?;
                got_snap = true;
            }
            (
                0,
                Message::TerminalEvent {
                    event_seq, event, ..
                },
            ) => {
                replayed.push((event_seq, event));
            }
            _ => {}
        }
    }
    client
        .conn
        .stream_mut()
        .set_read_timeout(Some(Duration::from_millis(120)))
        .map_err(|e| e.to_string())?;
    while let Ok((_, msg)) = client.conn.recv_message() {
        if let Message::TerminalEvent {
            event_seq, event, ..
        } = msg
        {
            replayed.push((event_seq, event));
        }
    }
    client
        .conn
        .stream_mut()
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;
    if !replayed.is_empty() {
        return Err(format!("RESYNC replayed side effects: {replayed:?}"));
    }

    // Reconnect observer with INCLUDE_EVENTS: must NOT replay historical side effects either!
    let mut reconnected =
        OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;
    reconnected.rpc(
        &Message::Subscribe {
            terminal_id: tref.terminal_id,
            incarnation: Some(tref.incarnation),
            priority: SubscriptionPriority::Normal,
            max_fps: 60,
            flags: SubscribeFlags(
                SubscribeFlags::REQUEST_INITIAL_SNAPSHOT
                    | SubscribeFlags::INCLUDE_EVENTS
                    | SubscribeFlags::READ_ONLY,
            ),
        },
        None,
    )?;
    reconnected
        .conn
        .stream_mut()
        .set_read_timeout(Some(Duration::from_millis(150)))
        .map_err(|e| e.to_string())?;
    while let Ok((_, msg)) = reconnected.conn.recv_message() {
        if let Message::TerminalEvent { event, .. } = msg {
            return Err(format!(
                "new subscriber replayed historical one-shot event: {event:?}"
            ));
        }
    }

    // Send extended inputs: INPUT_MOUSE, INPUT_FOCUS, Kitty/CSI-u INPUT_KEY, and 160 KiB fragmented INPUT_PASTE!
    for msg in [
        Message::InputMouse {
            terminal_ref: tref,
            kind: MouseEventKind::Press,
            button: MouseButton::Left,
            col: 4,
            row: 2,
            modifiers: Modifiers::NONE,
        },
        Message::InputMouse {
            terminal_ref: tref,
            kind: MouseEventKind::Release,
            button: MouseButton::Left,
            col: 4,
            row: 2,
            modifiers: Modifiers::NONE,
        },
        Message::InputMouse {
            terminal_ref: tref,
            kind: MouseEventKind::ScrollUp,
            button: MouseButton::None,
            col: 4,
            row: 2,
            modifiers: Modifiers::NONE,
        },
        Message::InputFocus {
            terminal_ref: tref,
            focused: true,
        },
        Message::InputFocus {
            terminal_ref: tref,
            focused: false,
        },
        Message::InputKey {
            terminal_ref: tref,
            key: KeyCode::Escape,
            modifiers: Modifiers::NONE,
            event_kind: KeyEventKind::Press,
        },
        Message::InputKey {
            terminal_ref: tref,
            key: KeyCode::Char('a'),
            modifiers: Modifiers(Modifiers::CTRL | Modifiers::SHIFT),
            event_kind: KeyEventKind::Press,
        },
        Message::InputKey {
            terminal_ref: tref,
            key: KeyCode::Char('a'),
            modifiers: Modifiers::NONE,
            event_kind: KeyEventKind::Release,
        },
    ] {
        client.rpc(&msg, Some(&mut grid))?;
    }

    // Verify FocusChanged events arrived on reconnected observer (in order: true then false)
    reconnected
        .conn
        .stream_mut()
        .set_read_timeout(Some(Duration::from_millis(300)))
        .map_err(|e| e.to_string())?;
    let mut focus_events = Vec::new();
    let f_end = Instant::now() + Duration::from_secs(2);
    while Instant::now() < f_end && focus_events.len() < 2 {
        if let Ok((
            _,
            Message::TerminalEvent {
                event: TerminalEvent::FocusChanged { focused },
                ..
            },
        )) = reconnected.conn.recv_message()
        {
            focus_events.push(focused);
        }
    }
    if focus_events != vec![true, false] {
        return Err(format!(
            "expected FocusChanged [true, false], got {focus_events:?}"
        ));
    }

    // Large 160 KiB paste containing embedded bracketed-paste breakout attempts, fragmented over 16 KiB frames!
    let mut large_paste = vec![b'P'; 160 * 1024];
    large_paste[1024..1030].copy_from_slice(b"\x1b[201~");
    large_paste[90_000..90_006].copy_from_slice(b"\x1b[200~");
    client.rpc(
        &Message::InputPaste {
            terminal_ref: tref,
            data: large_paste,
        },
        Some(&mut grid),
    )?;
    client.rpc(
        &Message::InputText {
            terminal_ref: tref,
            text: "__STOP__".into(),
        },
        Some(&mut grid),
    )?;

    // Wait for probe process to exit and verify exact PTY bytes received
    client.rpc(
        &Message::TerminalWait {
            terminal_ref: tref,
            timeout_ms: 8000,
        },
        None,
    )?;

    let captured = fs::read(&capture_bin).map_err(|e| format!("read captured stdin: {e}"))?;
    let expected_prefix = concat!(
        "\x1b[<0;5;3M",
        "\x1b[<0;5;3m",
        "\x1b[<64;5;3M",
        "\x1b[I",
        "\x1b[O",
        "\x1b[27u",
        "\x1b[97;6u",
        "\x1b[97;1:3u",
        "\x1b[200~",
    )
    .as_bytes();
    if !captured.starts_with(expected_prefix) {
        return Err(format!(
            "PTY stdin prefix mismatch: got {:?}",
            String::from_utf8_lossy(&captured[..captured.len().min(96)])
        ));
    }
    let expected_paste_body_len = (160 * 1024) - 12;
    let paste_end_marker = b"\x1b[201~__STOP__";
    if !captured.ends_with(paste_end_marker) {
        return Err("large bracketed paste did not end with sanitized \\x1b[201~__STOP__".into());
    }
    let actual_paste_body =
        &captured[expected_prefix.len()..captured.len() - paste_end_marker.len()];
    if actual_paste_body.len() != expected_paste_body_len
        || !actual_paste_body.iter().all(|&b| b == b'P')
    {
        return Err(format!(
            "large paste body mismatch: len {} != expected {}",
            actual_paste_body.len(),
            expected_paste_body_len
        ));
    }

    drop(reconnected);
    client.rpc(
        &Message::TerminalClose {
            terminal_ref: tref,
            force: true,
        },
        None,
    )?;
    daemon.stop_gracefully()?;
    Ok("all 6 ordered events, zero RESYNC/reconnect replay, SGR mouse, focus 1004, Kitty CSI-u, and 160 KiB fragmented paste verified".into())
}

fn check_capability_downgrade_and_negative_matrix(cfg: &OracleConfig) -> Result<String, String> {
    let ws = TempWorkspace::new("cap-downgrade")?;
    let sock = ws.path("hexomux.sock");
    let manifest = ws.path("manifest.json");
    let mut daemon = ExternalDaemon::start(&cfg.daemon_bin, &sock, &manifest)?;

    // 1. Capabilities::NONE rejects all gated opcodes cleanly and keeps connection alive
    let mut none = OracleConn::connect(&sock, Capabilities::NONE, MIN_FRAME_PAYLOAD_LEN)?;
    for msg in [
        Message::ScrollbackGet {
            terminal_ref: TerminalRef::new(1, 1),
            anchor: ScrollbackAnchor::OffsetFromBottom(0),
            limit: 4,
        },
        Message::InputMouse {
            terminal_ref: TerminalRef::new(1, 1),
            kind: MouseEventKind::Press,
            button: MouseButton::Left,
            col: 0,
            row: 0,
            modifiers: Modifiers::NONE,
        },
        Message::InputFocus {
            terminal_ref: TerminalRef::new(1, 1),
            focused: true,
        },
    ] {
        let code = none.rpc_expect_error(&msg)?;
        if code != ErrorCode::CapabilityNotNegotiated {
            return Err(format!("expected CapabilityNotNegotiated, got {code:?}"));
        }
    }
    // Malformed negative wire frame (corrupt ScrollbackAnchor tag = 99) -> server returns InvalidFrame
    // and closes only that bad connection without affecting other clients!
    {
        let bad_stream = connect_unix_stream(&sock).map_err(|e| e.to_string())?;
        bad_stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .map_err(|e| e.to_string())?;
        let mut bad_conn = FramedConn::new(bad_stream);
        bad_conn
            .send_message(
                1,
                &Message::Hello {
                    client_min_version: PROTOCOL_VERSION_V1,
                    client_max_version: PROTOCOL_VERSION_V1,
                    capabilities: Capabilities::ALL_V1,
                    max_frame_payload_len: DEFAULT_MAX_FRAME_PAYLOAD_LEN,
                    client_name: "bad-wire-client".into(),
                },
            )
            .map_err(|e| e.to_string())?;
        let _ = bad_conn.recv_message().map_err(|e| e.to_string())?;

        let mut corrupt_payload = Message::ScrollbackGet {
            terminal_ref: TerminalRef::new(1, 1),
            anchor: ScrollbackAnchor::OffsetFromBottom(0),
            limit: 4,
        }
        .encode_payload()
        .map_err(|e| e.to_string())?;
        corrupt_payload[16] = 99; // invalid ScrollbackAnchor tag
        let corrupt_frame = Frame {
            header: FrameHeader {
                version: PROTOCOL_VERSION_V1,
                opcode: Opcode::ScrollbackGet.to_u16(),
                flags: FrameFlags::NONE,
                request_id: 2,
                payload_len: corrupt_payload.len() as u32,
            },
            payload: corrupt_payload,
        };
        write_frame(
            bad_conn.stream_mut(),
            &corrupt_frame,
            DEFAULT_MAX_FRAME_PAYLOAD_LEN,
        )
        .map_err(|e| e.to_string())?;
        let (_, resp) = bad_conn.recv_message().map_err(|e| e.to_string())?;
        if !matches!(
            resp,
            Message::Error {
                code: ErrorCode::InvalidFrame,
                ..
            }
        ) {
            return Err(format!(
                "expected InvalidFrame for corrupt anchor, got {resp:?}"
            ));
        }
    }
    // `none` connection is STILL alive after bad client!
    let pong = none.rpc(
        &Message::Ping {
            nonce: 314,
            timestamp_us: 0,
        },
        None,
    )?;
    if !matches!(pong, Message::Pong { nonce: 314, .. }) {
        return Err(format!("expected Pong(314), got {pong:?}"));
    }
    drop(none);

    // 2. Downgrade client (CAP_SCROLLBACK only: NO CAP_KITTY_KEYBOARD, NO CAP_EVENTS_HYPERLINKS)
    //    verifies legacy Escape encoding (`\x1b` instead of `\x1b[27u`), stripped hyperlink_id == 0
    //    in both viewport and scrollback, and KITTY_KEYBOARD_ACTIVE == 0!
    let capture_bin = ws.path("legacy_stdin.bin");
    let script = ws.path("legacy_probe.py");
    fs::write(
        &script,
        format!(
            r#"import os, sys, tty, termios, select
fd = sys.stdin.fileno()
old = termios.tcgetattr(fd)
tty.setraw(fd)
out = sys.stdout.buffer
for i in range(12):
    out.write(f"\x1b]8;id=sb;https://sb.example/{{i}}\x1b\\SBLINK\x1b]8;;\x1b\\ {{i}}\r\n".encode())
out.write(b"\x1b[>3u\x1b]8;id=vp;https://vp.example\x1b\\VPLINK\x1b]8;;\x1b\\ READY\r\n")
out.flush()
r, _, _ = select.select([fd], [], [], 5.0)
data = os.read(fd, 64) if r else b""
with open({cap:?}, "wb") as f:
    f.write(data)
termios.tcsetattr(fd, termios.TCSADRAIN, old)
"#,
            cap = capture_bin.to_string_lossy()
        ),
    )
    .map_err(|e| e.to_string())?;

    let mut legacy = OracleConn::connect(
        &sock,
        Capabilities::SCROLLBACK,
        DEFAULT_MAX_FRAME_PAYLOAD_LEN,
    )?;
    let tref = match legacy.rpc(
        &Message::TerminalCreate {
            cols: 40,
            rows: 6,
            argv: vec!["python3".into(), script.to_string_lossy().into_owned()],
            cwd: Some(ws.root.to_string_lossy().into_owned()),
            env: vec![],
        },
        None,
    )? {
        Message::TerminalCreateResponse { info } => info.terminal_ref,
        other => return Err(format!("expected TerminalCreateResponse, got {other:?}")),
    };
    let mut lgrid = WireGrid::default();
    legacy.rpc(
        &Message::Subscribe {
            terminal_id: tref.terminal_id,
            incarnation: Some(tref.incarnation),
            priority: SubscriptionPriority::High,
            max_fps: 120,
            flags: SubscribeFlags(
                SubscribeFlags::REQUEST_INITIAL_SNAPSHOT | SubscribeFlags::INCLUDE_EVENTS,
            ),
        },
        Some(&mut lgrid),
    )?;
    legacy.wait_grid(&mut lgrid, Duration::from_secs(4), |g| {
        g.contains_text("READY") && g.scrollback_lines > 0
    })?;
    if (lgrid.modes.0 & TerminalModes::KITTY_KEYBOARD_ACTIVE) != 0 {
        return Err("KITTY_KEYBOARD_ACTIVE should be masked off for legacy client".into());
    }
    for row in &lgrid.rows_data {
        if row.cells.iter().any(|c| c.style.hyperlink_id != 0) {
            return Err("hyperlink_id must be 0 when CAP_EVENTS_HYPERLINKS not negotiated".into());
        }
    }
    let sb_page = legacy.rpc(
        &Message::ScrollbackGet {
            terminal_ref: tref,
            anchor: ScrollbackAnchor::OffsetFromBottom(0),
            limit: 16,
        },
        Some(&mut lgrid),
    )?;
    if let Message::ScrollbackPage { rows, .. } = sb_page {
        for row in &rows {
            if row.cells.iter().any(|c| c.style.hyperlink_id != 0) {
                return Err(
                    "scrollback hyperlink_id must be 0 when CAP_EVENTS_HYPERLINKS not negotiated"
                        .into(),
                );
            }
        }
    } else {
        return Err("expected ScrollbackPage".into());
    }
    // Send Escape from legacy client (without CAP_KITTY_KEYBOARD) -> PTY receives raw `\x1b`, NOT `\x1b[27u`!
    legacy.rpc(
        &Message::InputKey {
            terminal_ref: tref,
            key: KeyCode::Escape,
            modifiers: Modifiers::NONE,
            event_kind: KeyEventKind::Press,
        },
        Some(&mut lgrid),
    )?;
    legacy.rpc(
        &Message::TerminalWait {
            terminal_ref: tref,
            timeout_ms: 4000,
        },
        None,
    )?;
    let got = fs::read(&capture_bin).map_err(|e| format!("read legacy stdin: {e}"))?;
    if got != b"\x1b" {
        return Err(format!(
            "expected downgraded legacy Escape (0x1b), got {got:?}"
        ));
    }

    legacy.rpc(
        &Message::TerminalClose {
            terminal_ref: tref,
            force: true,
        },
        None,
    )?;
    daemon.stop_gracefully()?;
    Ok("unsupported-capability rejection, corrupt wire isolation, and hyperlink/Kitty downgrade verified".into())
}

fn check_pty_self_identity_env_and_secret_hygiene(cfg: &OracleConfig) -> Result<String, String> {
    let ws = TempWorkspace::new("self-id-env")?;
    let sock = ws.path("hexomux.sock");
    let manifest_path = ws.path("manifest.json");
    let dump_path = ws.path("env_dump.txt");

    let mut daemon = ExternalDaemon::start_with_args(
        &cfg.daemon_bin,
        &sock,
        &manifest_path,
        &["--manifest-exclude-env", "TEMP_PREFIX_*"],
    )?;
    let mut client =
        OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;

    let dump_script = format!(
        "printf 'TID=%s\\nINC=%s\\nSOCK=%s\\nEPH=%s\\nKEY=%s\\nPREF=%s\\nKEEP=%s\\nMETA=%s\\n' \
         \"$HEXOMUX_TERMINAL_ID\" \"$HEXOMUX_INCARNATION\" \"$HEXOMUX_SOCKET\" \
         \"$MY_EPHEMERAL\" \"$OPENAI_API_KEY\" \"$TEMP_PREFIX_FOO\" \"$CUSTOM_KEEP\" \"$HEXOMUX_EPHEMERAL_ENV\" \
         > '{p}.tmp' && mv '{p}.tmp' '{p}'; sleep 30",
        p = dump_path.display()
    );

    let tref = match client.rpc(
        &Message::TerminalCreate {
            cols: 80,
            rows: 24,
            argv: vec!["/bin/sh".into(), "-c".into(), dump_script.clone()],
            cwd: Some(ws.root.to_string_lossy().into_owned()),
            env: vec![
                ("HEXOMUX_TERMINAL_ID".into(), "999999".into()),
                ("HEXOMUX_INCARNATION".into(), "888888".into()),
                ("HEXOMUX_SOCKET".into(), "/spoofed/path.sock".into()),
                ("HEXOMUX_EPHEMERAL_ENV".into(), "MY_EPHEMERAL".into()),
                ("MY_EPHEMERAL".into(), "ephemeral-val-1".into()),
                ("OPENAI_API_KEY".into(), "sk-super-secret".into()),
                ("TEMP_PREFIX_FOO".into(), "excluded-by-cli".into()),
                ("CUSTOM_KEEP".into(), "persisted-value".into()),
            ],
        },
        None,
    )? {
        Message::TerminalCreateResponse { info } => info.terminal_ref,
        other => return Err(format!("expected TerminalCreateResponse, got {other:?}")),
    };

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !dump_path.exists() {
        std::thread::sleep(Duration::from_millis(20));
    }
    let dumped = fs::read_to_string(&dump_path)
        .map_err(|e| format!("failed to read initial env dump: {e}"))?;
    let expected_sock = sock.to_string_lossy();
    for needle in [
        format!("TID={}", tref.terminal_id.0),
        "INC=1".to_string(),
        format!("SOCK={expected_sock}"),
        "EPH=ephemeral-val-1".to_string(),
        "KEY=sk-super-secret".to_string(),
        "PREF=excluded-by-cli".to_string(),
        "KEEP=persisted-value".to_string(),
        "META=\n".to_string(),
    ] {
        if !dumped.contains(&needle) {
            return Err(format!("missing `{needle}` in child env dump:\n{dumped}"));
        }
    }

    // Verify manifest.json persisted ONLY CUSTOM_KEEP and excluded secrets, ephemeral vars, and self-identity vars
    let raw_manifest =
        fs::read_to_string(&manifest_path).map_err(|e| format!("failed to read manifest: {e}"))?;
    let parsed_manifest: serde_json::Value =
        serde_json::from_str(&raw_manifest).map_err(|e| format!("invalid manifest JSON: {e}"))?;
    let manifest_env = parsed_manifest["terminals"][0]["env"]
        .as_array()
        .ok_or_else(|| format!("manifest.terminals[0].env missing:\n{raw_manifest}"))?;
    let env_json = serde_json::to_string(manifest_env).unwrap_or_default();
    if manifest_env.len() != 1
        || manifest_env[0][0].as_str() != Some("CUSTOM_KEEP")
        || manifest_env[0][1].as_str() != Some("persisted-value")
    {
        return Err(format!(
            "expected manifest env to contain ONLY CUSTOM_KEEP=persisted-value, got {env_json}"
        ));
    }
    for forbidden_value in [
        "ephemeral-val-1",
        "sk-super-secret",
        "excluded-by-cli",
        "/spoofed/path.sock",
    ] {
        if raw_manifest.contains(forbidden_value) {
            return Err(format!(
                "secret/ephemeral/spoofed value `{forbidden_value}` leaked into manifest:\n{raw_manifest}"
            ));
        }
    }

    // Respawn and verify HEXOMUX_INCARNATION increments to 2 while TID and SOCKET remain authoritative
    let _ = fs::remove_file(&dump_path);
    let tref2 = match client.rpc(
        &Message::TerminalRespawn {
            terminal_ref: tref,
            argv: vec![],
            cwd: None,
            env: vec![],
        },
        None,
    )? {
        Message::TerminalRespawnResponse { info } => info.terminal_ref,
        other => return Err(format!("expected TerminalRespawnResponse, got {other:?}")),
    };
    if tref2.terminal_id != tref.terminal_id || tref2.incarnation.0 != 2 {
        return Err(format!("unexpected respawned ref: {tref2:?}"));
    }

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !dump_path.exists() {
        std::thread::sleep(Duration::from_millis(20));
    }
    let dumped2 = fs::read_to_string(&dump_path)
        .map_err(|e| format!("failed to read respawn env dump: {e}"))?;
    for needle in [
        format!("TID={}", tref.terminal_id.0),
        "INC=2".to_string(),
        format!("SOCK={expected_sock}"),
        "KEEP=persisted-value".to_string(),
        "EPH=\n".to_string(),
        "KEY=\n".to_string(),
    ] {
        if !dumped2.contains(&needle) {
            return Err(format!(
                "missing `{needle}` in respawn env dump:\n{dumped2}"
            ));
        }
    }

    client.close_terminal(tref2)?;
    daemon.stop_gracefully()?;
    Ok("PTY self-identity env injection (create+respawn) and manifest secret/ephemeral exclusion verified".into())
}

fn check_terminal_metadata_describe_labels_and_cwd_checkpoint(
    cfg: &OracleConfig,
) -> Result<String, String> {
    let ws = TempWorkspace::new("metadata")?;
    let sock = ws.path("hexomux.sock");
    let manifest_path = ws.path("manifest.json");
    let dir_a = ws.path("dir_a");
    let dir_b = ws.path("dir_b");
    let dir_c = ws.path("dir_c");
    fs::create_dir_all(&dir_a).map_err(|e| e.to_string())?;
    fs::create_dir_all(&dir_b).map_err(|e| e.to_string())?;
    fs::create_dir_all(&dir_c).map_err(|e| e.to_string())?;

    let mut daemon1 = ExternalDaemon::start(&cfg.daemon_bin, &sock, &manifest_path)?;

    // 1. Legacy client without CAP_TERMINAL_METADATA must be rejected cleanly
    let mut legacy =
        OracleConn::connect(&sock, Capabilities::V1_BASE, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;
    let err_desc = legacy.rpc_expect_error(&Message::TerminalDescribe {
        terminal_id: TerminalId(1001),
        incarnation: None,
    })?;
    if err_desc != ErrorCode::CapabilityNotNegotiated {
        return Err(format!(
            "expected CapabilityNotNegotiated for TerminalDescribe, got {err_desc:?}"
        ));
    }
    let err_lbl = legacy.rpc_expect_error(&Message::TerminalSetLabels {
        terminal_id: TerminalId(1001),
        incarnation: None,
        replace: false,
        set: BTreeMap::new(),
        remove: vec![],
    })?;
    if err_lbl != ErrorCode::CapabilityNotNegotiated {
        return Err(format!(
            "expected CapabilityNotNegotiated for TerminalSetLabels, got {err_lbl:?}"
        ));
    }
    drop(legacy);

    // 2. Client with ALL_V1 spawns an interactive shell in dir_a
    let mut client =
        OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;
    let tref = match client.rpc(
        &Message::TerminalCreate {
            cols: 80,
            rows: 24,
            argv: vec!["/bin/sh".into()],
            cwd: Some(dir_a.to_string_lossy().into_owned()),
            env: vec![
                ("PS1".into(), "META$ ".into()),
                ("HEXOMUX_LABEL_role".into(), "initial".into()),
                ("HEXOMUX_LABEL_dropme".into(), "bye".into()),
            ],
        },
        None,
    )? {
        Message::TerminalCreateResponse { info } => info.terminal_ref,
        other => return Err(format!("expected TerminalCreateResponse, got {other:?}")),
    };

    // Wait briefly for shell to start, check initial metadata (owner_connected=false, subscriber_count=0)
    let details0 = match client.rpc(
        &Message::TerminalDescribe {
            terminal_id: tref.terminal_id,
            incarnation: Some(tref.incarnation),
        },
        None,
    )? {
        Message::TerminalDescribeResponse { details } => details,
        other => return Err(format!("expected TerminalDescribeResponse, got {other:?}")),
    };
    if details0.shell_pid.is_none()
        || details0.foreground_pid.is_none()
        || details0.foreground_comm.is_none()
        || details0.argv != vec!["/bin/sh".to_string()]
        || details0.labels.get("role").map(String::as_str) != Some("initial")
        || details0.owner_connected
        || details0.subscriber_count != 0
    {
        return Err(format!("unexpected initial details: {details0:?}"));
    }

    // Attach owner + read-only observer and verify owner_connected=true, subscriber_count=2
    let mut owner_grid = WireGrid::default();
    client.rpc(
        &Message::Subscribe {
            terminal_id: tref.terminal_id,
            incarnation: Some(tref.incarnation),
            priority: SubscriptionPriority::High,
            max_fps: 120,
            flags: SubscribeFlags(SubscribeFlags::REQUEST_INITIAL_SNAPSHOT),
        },
        Some(&mut owner_grid),
    )?;
    let mut obs = OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;
    obs.rpc(
        &Message::Subscribe {
            terminal_id: tref.terminal_id,
            incarnation: Some(tref.incarnation),
            priority: SubscriptionPriority::Low,
            max_fps: 30,
            flags: SubscribeFlags(
                SubscribeFlags::REQUEST_INITIAL_SNAPSHOT | SubscribeFlags::READ_ONLY,
            ),
        },
        None,
    )?;

    // cd into dir_b WITHOUT OSC 7 -> verify OS /proc lookup returns dir_b!
    client.rpc(
        &Message::InputText {
            terminal_ref: tref,
            text: format!("cd '{}' && echo AT_DIR_B\n", dir_b.display()),
        },
        Some(&mut owner_grid),
    )?;
    client.wait_grid(&mut owner_grid, Duration::from_secs(4), |g| {
        g.contains_text("AT_DIR_B")
    })?;

    let details_b = match client.rpc(
        &Message::TerminalDescribe {
            terminal_id: tref.terminal_id,
            incarnation: None,
        },
        Some(&mut owner_grid),
    )? {
        Message::TerminalDescribeResponse { details } => details,
        other => return Err(format!("expected TerminalDescribeResponse, got {other:?}")),
    };
    let canon_b = fs::canonicalize(&dir_b).unwrap_or_else(|_| dir_b.clone());
    let canon_got_b =
        fs::canonicalize(&details_b.cwd).unwrap_or_else(|_| PathBuf::from(&details_b.cwd));
    if canon_got_b != canon_b || !details_b.owner_connected || details_b.subscriber_count != 2 {
        return Err(format!(
            "expected live cwd={canon_b:?}, owner=true, subs=2; got {details_b:?}"
        ));
    }

    // Emit OSC 7 -> verify TERMINAL_DESCRIBE picks up OSC 7 path
    client.rpc(
        &Message::InputText {
            terminal_ref: tref,
            text: "printf '\\033]7;file://localhost/tmp/osc7-meta-dir\\007OSC7_OK\\n'\n".into(),
        },
        Some(&mut owner_grid),
    )?;
    client.wait_grid(&mut owner_grid, Duration::from_secs(4), |g| {
        g.contains_text("OSC7_OK")
    })?;
    let details_osc7 = match client.rpc(
        &Message::TerminalDescribe {
            terminal_id: tref.terminal_id,
            incarnation: None,
        },
        Some(&mut owner_grid),
    )? {
        Message::TerminalDescribeResponse { details } => details,
        other => return Err(format!("expected TerminalDescribeResponse, got {other:?}")),
    };
    if details_osc7.cwd != "/tmp/osc7-meta-dir" {
        return Err(format!(
            "expected OSC 7 cwd /tmp/osc7-meta-dir, got {:?}",
            details_osc7.cwd
        ));
    }

    // Mutate labels via TERMINAL_SET_LABELS (merge + remove) and verify describe + manifest
    let mut set_map = BTreeMap::new();
    set_map.insert("role".into(), "agent".into());
    set_map.insert("plan".into(), "shl-103".into());
    client.rpc(
        &Message::TerminalSetLabels {
            terminal_id: tref.terminal_id,
            incarnation: Some(tref.incarnation),
            replace: false,
            set: set_map,
            remove: vec!["dropme".into()],
        },
        Some(&mut owner_grid),
    )?;
    let details_lbl = match client.rpc(
        &Message::TerminalDescribe {
            terminal_id: tref.terminal_id,
            incarnation: None,
        },
        Some(&mut owner_grid),
    )? {
        Message::TerminalDescribeResponse { details } => details,
        other => return Err(format!("expected TerminalDescribeResponse, got {other:?}")),
    };
    if details_lbl.labels.get("role").map(String::as_str) != Some("agent")
        || details_lbl.labels.get("plan").map(String::as_str) != Some("shl-103")
        || details_lbl.labels.contains_key("dropme")
    {
        return Err(format!(
            "unexpected labels after merge/remove: {:?}",
            details_lbl.labels
        ));
    }

    // cd into dir_c and gracefully shut down daemon -> manifest cwd MUST checkpoint to dir_c!
    client.rpc(
        &Message::InputText {
            terminal_ref: tref,
            text: format!("cd '{}' && echo AT_DIR_C\n", dir_c.display()),
        },
        Some(&mut owner_grid),
    )?;
    client.wait_grid(&mut owner_grid, Duration::from_secs(4), |g| {
        g.contains_text("AT_DIR_C")
    })?;

    drop(obs);
    drop(client);
    daemon1.stop_gracefully()?;

    let raw_manifest = fs::read_to_string(&manifest_path)
        .map_err(|e| format!("failed to read checkpointed manifest: {e}"))?;
    let parsed: serde_json::Value =
        serde_json::from_str(&raw_manifest).map_err(|e| format!("invalid manifest JSON: {e}"))?;
    let saved_cwd = parsed["terminals"][0]["cwd"].as_str().unwrap_or("");
    let canon_c = fs::canonicalize(&dir_c).unwrap_or_else(|_| dir_c.clone());
    let canon_saved = fs::canonicalize(saved_cwd).unwrap_or_else(|_| PathBuf::from(saved_cwd));
    if canon_saved != canon_c {
        return Err(format!(
            "manifest cwd not updated on shutdown: expected {canon_c:?}, got {saved_cwd:?}"
        ));
    }
    if parsed["terminals"][0]["labels"]["plan"].as_str() != Some("shl-103")
        || !parsed["terminals"][0]["labels"]["dropme"].is_null()
    {
        return Err(format!(
            "manifest labels not persisted after TERMINAL_SET_LABELS: {raw_manifest}"
        ));
    }

    Ok("CAP_TERMINAL_METADATA (live /proc + OSC 7 cwd, PIDs/comm/argv, mutable labels, shutdown cwd checkpoint) verified".into())
}

fn check_ownership_takeover_and_lifecycle_push_stream(
    cfg: &OracleConfig,
) -> Result<String, String> {
    let ws = TempWorkspace::new("owner-lifecycle")?;
    let sock = ws.path("hexomux.sock");
    let manifest_path = ws.path("manifest.json");
    let mut daemon = ExternalDaemon::start(&cfg.daemon_bin, &sock, &manifest_path)?;

    // 1. Negative capability gating checks for TAKE_OWNERSHIP & SUBSCRIBE_LIFECYCLE
    let mut legacy =
        OracleConn::connect(&sock, Capabilities::V1_BASE, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;
    let err_lc = legacy.rpc_expect_error(&Message::SubscribeLifecycle)?;
    if err_lc != ErrorCode::CapabilityNotNegotiated {
        return Err(format!(
            "expected CapabilityNotNegotiated for SubscribeLifecycle, got {err_lc:?}"
        ));
    }
    let err_take = legacy.rpc_expect_error(&Message::Subscribe {
        terminal_id: TerminalId(1001),
        incarnation: None,
        priority: SubscriptionPriority::High,
        max_fps: 60,
        flags: SubscribeFlags(SubscribeFlags::TAKE_OWNERSHIP),
    })?;
    if err_take != ErrorCode::CapabilityNotNegotiated {
        return Err(format!(
            "expected CapabilityNotNegotiated for TAKE_OWNERSHIP, got {err_take:?}"
        ));
    }
    drop(legacy);

    // 2. Subscribe lifecycle watcher BEFORE creating any terminal
    let mut watcher =
        OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;
    watcher.rpc(&Message::SubscribeLifecycle, None)?;

    let mut client_a =
        OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;
    let mut client_b =
        OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;
    let mut client_c =
        OracleConn::connect(&sock, Capabilities::ALL_V1, DEFAULT_MAX_FRAME_PAYLOAD_LEN)?;

    let tref = match client_a.rpc(
        &Message::TerminalCreate {
            cols: 80,
            rows: 24,
            argv: vec!["/bin/sh".into()],
            cwd: Some(ws.root.to_string_lossy().into_owned()),
            env: vec![("PS1".into(), "LC$ ".into())],
        },
        None,
    )? {
        Message::TerminalCreateResponse { info } => info.terminal_ref,
        other => return Err(format!("expected TerminalCreateResponse, got {other:?}")),
    };

    // Invalid TAKE_OWNERSHIP combinations must be rejected with InvalidArgument
    let err_ro = client_b.rpc_expect_error(&Message::Subscribe {
        terminal_id: tref.terminal_id,
        incarnation: Some(tref.incarnation),
        priority: SubscriptionPriority::High,
        max_fps: 60,
        flags: SubscribeFlags(SubscribeFlags::TAKE_OWNERSHIP | SubscribeFlags::READ_ONLY),
    })?;
    if err_ro != ErrorCode::InvalidArgument {
        return Err(format!(
            "expected InvalidArgument for TAKE_OWNERSHIP|READ_ONLY, got {err_ro:?}"
        ));
    }

    // Client A acquires initial ownership; Client C attaches as read-only observer
    let mut grid_a = WireGrid::default();
    let sub_a = client_a.rpc(
        &Message::Subscribe {
            terminal_id: tref.terminal_id,
            incarnation: Some(tref.incarnation),
            priority: SubscriptionPriority::High,
            max_fps: 120,
            flags: SubscribeFlags(
                SubscribeFlags::REQUEST_INITIAL_SNAPSHOT | SubscribeFlags::INCLUDE_EVENTS,
            ),
        },
        Some(&mut grid_a),
    )?;
    if !matches!(
        sub_a,
        Message::SubscribeResponse {
            priority: SubscriptionPriority::High,
            ..
        }
    ) {
        return Err(format!("Client A expected High ownership, got {sub_a:?}"));
    }

    let mut grid_c = WireGrid::default();
    client_c.rpc(
        &Message::Subscribe {
            terminal_id: tref.terminal_id,
            incarnation: Some(tref.incarnation),
            priority: SubscriptionPriority::Normal,
            max_fps: 60,
            flags: SubscribeFlags(
                SubscribeFlags::REQUEST_INITIAL_SNAPSHOT
                    | SubscribeFlags::INCLUDE_EVENTS
                    | SubscribeFlags::READ_ONLY,
            ),
        },
        Some(&mut grid_c),
    )?;

    // Client B explicitly takes over ownership via TAKE_OWNERSHIP!
    let mut grid_b = WireGrid::default();
    let sub_b = client_b.rpc(
        &Message::Subscribe {
            terminal_id: tref.terminal_id,
            incarnation: Some(tref.incarnation),
            priority: SubscriptionPriority::High,
            max_fps: 120,
            flags: SubscribeFlags(
                SubscribeFlags::REQUEST_INITIAL_SNAPSHOT
                    | SubscribeFlags::INCLUDE_EVENTS
                    | SubscribeFlags::TAKE_OWNERSHIP,
            ),
        },
        Some(&mut grid_b),
    )?;
    if !matches!(
        sub_b,
        Message::SubscribeResponse {
            priority: SubscriptionPriority::High,
            ..
        }
    ) {
        return Err(format!("Client B expected High takeover, got {sub_b:?}"));
    }

    // Client A must receive OwnershipChanged { owner_connected: true, is_owner: false }
    let wait_ownership = |conn: &mut OracleConn,
                          expected_connected: bool,
                          expected_is_owner: bool|
     -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(3);
        let _ = conn
            .conn
            .stream()
            .set_read_timeout(Some(Duration::from_millis(50)));
        let res = loop {
            if Instant::now() >= deadline {
                break Err(format!(
                    "timed out waiting for OwnershipChanged({expected_connected}, {expected_is_owner})"
                ));
            }
            match conn.conn.recv_message() {
                Ok((
                    _,
                    Message::TerminalEvent {
                        event:
                            TerminalEvent::OwnershipChanged {
                                owner_connected,
                                is_owner,
                            },
                        ..
                    },
                )) => {
                    if owner_connected == expected_connected && is_owner == expected_is_owner {
                        break Ok(());
                    }
                }
                Ok(_) => continue,
                Err(ProtocolError::Io(ref e))
                    if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    continue;
                }
                Err(e) => break Err(format!("recv error waiting for OwnershipChanged: {e}")),
            }
        };
        let _ = conn
            .conn
            .stream()
            .set_read_timeout(Some(Duration::from_secs(5)));
        res
    };

    wait_ownership(&mut client_a, true, false)?;
    wait_ownership(&mut client_c, true, false)?;

    // Demoted Client A must now be rejected with ReadOnly on both INPUT and RESIZE!
    let err_a_in = client_a.rpc_expect_error(&Message::InputText {
        terminal_ref: tref,
        text: "denied\n".into(),
    })?;
    let err_a_rsz = client_a.rpc_expect_error(&Message::Resize {
        terminal_ref: tref,
        cols: 90,
        rows: 25,
        cell_width_px: 0,
        cell_height_px: 0,
    })?;
    if err_a_in != ErrorCode::ReadOnly || err_a_rsz != ErrorCode::ReadOnly {
        return Err(format!(
            "demoted Client A should get ReadOnly, got input={err_a_in:?}, resize={err_a_rsz:?}"
        ));
    }

    // New owner Client B can resize and send title + OSC 7 cwd + exit 7!
    client_b.rpc(
        &Message::Resize {
            terminal_ref: tref,
            cols: 84,
            rows: 24,
            cell_width_px: 0,
            cell_height_px: 0,
        },
        Some(&mut grid_b),
    )?;
    client_b.rpc(
        &Message::InputText {
            terminal_ref: tref,
            text:
                "printf '\\033]2;lc-title\\007\\033]7;file://localhost/tmp/lc-cwd\\007'; exit 7\n"
                    .into(),
        },
        Some(&mut grid_b),
    )?;

    // Wait for Client B's terminal exit
    let wait_resp = client_b.rpc(
        &Message::TerminalWait {
            terminal_ref: tref,
            timeout_ms: 4000,
        },
        Some(&mut grid_b),
    )?;
    if !matches!(
        wait_resp,
        Message::TerminalWaitResponse {
            status: WaitStatus::Exited {
                exit_code: Some(7),
                ..
            },
            ..
        }
    ) {
        return Err(format!("expected exit_code 7, got {wait_resp:?}"));
    }

    // Client B unsubscribes -> Client A receives OwnershipChanged { owner_connected: false, is_owner: false }
    client_b.rpc(
        &Message::Unsubscribe {
            terminal_id: tref.terminal_id,
        },
        None,
    )?;
    wait_ownership(&mut client_a, false, false)?;

    // Respawn and close terminal to trigger Respawned + Closed lifecycle events
    let tref2 = match client_b.rpc(
        &Message::TerminalRespawn {
            terminal_ref: tref,
            argv: vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()],
            cwd: None,
            env: vec![],
        },
        None,
    )? {
        Message::TerminalRespawnResponse { info } => info.terminal_ref,
        other => return Err(format!("expected TerminalRespawnResponse, got {other:?}")),
    };
    client_b.close_terminal(tref2)?;

    // Drain lifecycle watcher and assert all 6 lifecycle event kinds arrived in monotonic seq order!
    let mut saw_created = false;
    let mut saw_title = false;
    let mut saw_cwd = false;
    let mut saw_exited = false;
    let mut saw_respawned = false;
    let mut saw_closed = false;
    let mut last_seq = 0u64;

    let deadline = Instant::now() + Duration::from_secs(4);
    let _ = watcher
        .conn
        .stream()
        .set_read_timeout(Some(Duration::from_millis(50)));
    while Instant::now() < deadline
        && !(saw_created && saw_title && saw_cwd && saw_exited && saw_respawned && saw_closed)
    {
        match watcher.conn.recv_message() {
            Ok((_, Message::LifecycleEvent { seq, event })) => {
                if seq <= last_seq {
                    return Err(format!("non-monotonic lifecycle seq {seq} <= {last_seq}"));
                }
                last_seq = seq;
                match event {
                    LifecycleEvent::Created { info } if info.terminal_ref == tref => {
                        saw_created = true;
                    }
                    LifecycleEvent::TitleChanged {
                        terminal_ref,
                        title,
                    } if terminal_ref == tref && title == "lc-title" => {
                        saw_title = true;
                    }
                    LifecycleEvent::CwdChanged { terminal_ref, cwd }
                        if terminal_ref == tref && cwd == "/tmp/lc-cwd" =>
                    {
                        saw_cwd = true;
                    }
                    LifecycleEvent::Exited {
                        terminal_ref,
                        exit_code: Some(7),
                        ..
                    } if terminal_ref == tref => {
                        saw_exited = true;
                    }
                    LifecycleEvent::Respawned { info } if info.terminal_ref == tref2 => {
                        saw_respawned = true;
                    }
                    LifecycleEvent::Closed { terminal_ref } if terminal_ref == tref2 => {
                        saw_closed = true;
                    }
                    _ => {}
                }
            }
            Ok(_) => continue,
            Err(ProtocolError::Io(ref e))
                if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                continue;
            }
            Err(e) => return Err(format!("lifecycle watcher recv failed: {e}")),
        }
    }
    let _ = watcher
        .conn
        .stream()
        .set_read_timeout(Some(Duration::from_secs(5)));

    if !(saw_created && saw_title && saw_cwd && saw_exited && saw_respawned && saw_closed) {
        return Err(format!(
            "missing lifecycle events: created={saw_created} title={saw_title} cwd={saw_cwd} exited={saw_exited} respawned={saw_respawned} closed={saw_closed}"
        ));
    }

    // UnsubscribeLifecycle stops subsequent pushes
    watcher.rpc(&Message::UnsubscribeLifecycle, None)?;
    let tref3 = match client_b.rpc(
        &Message::TerminalCreate {
            cols: 80,
            rows: 24,
            argv: vec!["/bin/sh".into(), "-c".into(), "true".into()],
            cwd: Some(ws.root.to_string_lossy().into_owned()),
            env: vec![],
        },
        None,
    )? {
        Message::TerminalCreateResponse { info } => info.terminal_ref,
        other => return Err(format!("expected TerminalCreateResponse, got {other:?}")),
    };
    client_b.close_terminal(tref3)?;
    let pong = watcher.rpc(
        &Message::Ping {
            nonce: 99,
            timestamp_us: 0,
        },
        None,
    )?;
    if !matches!(pong, Message::Pong { nonce: 99, .. }) {
        return Err(format!("expected Pong(99), got {pong:?}"));
    }

    drop(client_a);
    drop(client_b);
    drop(client_c);
    drop(watcher);
    daemon.stop_gracefully()?;
    Ok("TAKE_OWNERSHIP takeover/demotion, OwnershipChanged push, and CAP_LIFECYCLE_EVENTS stream verified".into())
}
