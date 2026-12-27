use std::fs;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand};
use hexomux::attach::{detach_local_clients, parse_detach_key, run_attach, AttachOptions};
use hexomux::{parse_hex_bytes, parse_key_spec, HexomuxClient, WaitTextOutcome};
use hexomux_daemon::{
    default_manifest_path, default_socket_path, run_daemon_foreground, DaemonConfig,
    LABEL_ENV_PREFIX,
};
use hexomux_proto::{
    CursorShape, Incarnation, KeyCode, KeyEventKind, Modifiers, ScreenKind, SignalKind, TerminalId,
    TerminalInfo, TerminalState, WaitStatus,
};
use serde::Serialize;

#[derive(Parser, Debug)]
#[command(
    name = "hexomux",
    version,
    about = "Standalone Rust terminal multiplexer CLI"
)]
struct Cli {
    /// Path to the hexomuxd Unix domain socket
    #[arg(long, env = "HEXOMUX_SOCKET", global = true)]
    socket: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Run the standalone hexomux daemon in the foreground
    Daemon {
        /// Plain-JSON restorable manifest path
        #[arg(long, env = "HEXOMUX_MANIFEST")]
        manifest: Option<PathBuf>,
        /// Disable manifest persistence (ephemeral daemon)
        #[arg(long)]
        no_manifest: bool,
        /// Store both hexomux.sock and manifest.json in this directory
        #[arg(long)]
        state_dir: Option<PathBuf>,
        /// Negotiable wire frame payload ceiling in bytes
        #[arg(long)]
        max_frame_payload: Option<u32>,
        /// Default subscriber FPS cap
        #[arg(long, default_value_t = 60)]
        default_fps: u16,
        /// Number of !Send libghostty-vt worker shards
        #[arg(long)]
        shards: Option<usize>,
    },

    /// Create a new terminal running a command or default shell
    Create {
        #[arg(long, default_value_t = 80)]
        cols: u16,
        #[arg(long, default_value_t = 24)]
        rows: u16,
        #[arg(long)]
        cwd: Option<String>,
        /// Environment variables (KEY=VALUE), repeatable
        #[arg(long = "env", value_name = "KEY=VALUE")]
        envs: Vec<String>,
        /// Optional manifest string labels (KEY=VALUE), repeatable
        #[arg(long = "label", value_name = "KEY=VALUE")]
        labels: Vec<String>,
        /// Print machine-readable JSON
        #[arg(long)]
        json: bool,
        /// Command and arguments (defaults to $SHELL or /bin/sh)
        #[arg(trailing_var_arg = true)]
        command: Vec<String>,
    },

    /// List all running and exited/restorable terminals
    List {
        /// Print machine-readable JSON
        #[arg(long)]
        json: bool,
    },

    /// Attach to a live terminal stream (Ctrl-] to detach without killing the terminal)
    Attach {
        /// Opaque terminal ID
        terminal_id: u64,
        /// Require exact incarnation (default: latest)
        #[arg(long)]
        incarnation: Option<u64>,
        /// Detach key (e.g. ctrl-], ctrl-b, none)
        #[arg(long, default_value = "ctrl-]")]
        detach_key: String,
        /// Do not forward stdin to the terminal
        #[arg(long)]
        read_only: bool,
        /// Do not resize remote terminal to local TTY dimensions
        #[arg(long)]
        no_resize: bool,
        /// Subscription FPS cap
        #[arg(long, default_value_t = 60)]
        fps: u16,
        /// Optional maximum frames to receive before detaching cleanly
        #[arg(long)]
        max_frames: Option<u64>,
    },

    /// Cleanly detach local hexomux attach client(s) from a terminal while keeping it alive
    Detach {
        /// Opaque terminal ID
        terminal_id: u64,
    },

    /// Send a POSIX signal to a running terminal
    Signal {
        /// Opaque terminal ID
        terminal_id: u64,
        /// Signal name (INT, TERM, KILL, HUP, QUIT, STOP, CONT, USR1, USR2) or number
        signal: String,
        /// Require exact incarnation (default: current)
        #[arg(long)]
        incarnation: Option<u64>,
    },

    /// Send UTF-8 text, special keys/modifiers, or bounded bracketed paste to a detached terminal
    Send {
        /// Opaque terminal ID
        terminal_id: u64,
        /// Optional UTF-8 text to deliver via INPUT_TEXT
        text: Option<String>,
        /// Require exact incarnation (default: current)
        #[arg(long)]
        incarnation: Option<u64>,
        /// Read UTF-8 text from stdin and deliver via INPUT_TEXT
        #[arg(long)]
        stdin: bool,
        /// Send a special key or modified key via INPUT_KEY (repeatable, e.g. Enter, Escape, ctrl-c, alt-x, shift-tab, Up)
        #[arg(long = "key", value_name = "SPEC")]
        keys: Vec<String>,
        /// Send bounded bracketed paste text via INPUT_PASTE
        #[arg(long)]
        paste: Option<String>,
        /// Read bytes from a file (or `-` for stdin) and send via INPUT_PASTE
        #[arg(long)]
        paste_file: Option<PathBuf>,
        /// Send raw hex-encoded bytes via INPUT_RAW
        #[arg(long)]
        raw_hex: Option<String>,
        /// Append an Enter key press after delivering input
        #[arg(long)]
        enter: bool,
    },

    /// Capture the current visible viewport of a terminal strictly as a read-only observer
    Capture {
        /// Opaque terminal ID
        terminal_id: u64,
        /// Require exact incarnation (default: current)
        #[arg(long)]
        incarnation: Option<u64>,
        /// Preserve ANSI SGR colors and attributes
        #[arg(long)]
        ansi: bool,
        /// Print machine-readable JSON (grid dimensions, cursor, screen, lines, text)
        #[arg(long)]
        json: bool,
    },

    /// Wait for a terminal process to exit, or for visible screen text to appear (--text)
    Wait {
        /// Opaque terminal ID
        terminal_id: u64,
        /// Require exact incarnation (default: current)
        #[arg(long)]
        incarnation: Option<u64>,
        /// Wait as a read-only observer until the visible viewport contains this substring
        #[arg(long)]
        text: Option<String>,
        /// Timeout in milliseconds (0 = poll immediately for exit, omit = wait indefinitely)
        #[arg(long)]
        timeout_ms: Option<u32>,
        /// Print machine-readable JSON
        #[arg(long)]
        json: bool,
    },

    /// Explicitly respawn an exited/restorable (or running) terminal with a new incarnation
    Respawn {
        /// Opaque terminal ID
        terminal_id: u64,
        /// Require exact current incarnation (default: current)
        #[arg(long)]
        incarnation: Option<u64>,
        #[arg(long)]
        cwd: Option<String>,
        /// Environment variables (KEY=VALUE), repeatable
        #[arg(long = "env", value_name = "KEY=VALUE")]
        envs: Vec<String>,
        /// Optional manifest string labels (KEY=VALUE), repeatable
        #[arg(long = "label", value_name = "KEY=VALUE")]
        labels: Vec<String>,
        /// Print machine-readable JSON
        #[arg(long)]
        json: bool,
        /// Override command and arguments (omit to reuse manifest descriptor)
        #[arg(trailing_var_arg = true)]
        command: Vec<String>,
    },

    /// Close a terminal, terminate its child process, and remove it from the manifest
    Close {
        /// Opaque terminal ID
        terminal_id: u64,
        /// Require exact incarnation (default: current)
        #[arg(long)]
        incarnation: Option<u64>,
        /// Send SIGKILL immediately instead of graceful SIGHUP
        #[arg(short, long)]
        force: bool,
    },

    /// Ping the daemon and report round-trip latency
    Ping,
}

#[derive(Serialize)]
struct JsonTerminal {
    terminal_id: u64,
    incarnation: u64,
    cols: u16,
    rows: u16,
    state: &'static str,
    exit_code: Option<i32>,
    signal: Option<u32>,
    title: String,
    created_at_ms: u64,
}

impl From<&TerminalInfo> for JsonTerminal {
    fn from(info: &TerminalInfo) -> Self {
        let (state, exit_code, signal) = match info.state {
            TerminalState::Running => ("running", None, None),
            TerminalState::Exited { exit_code, signal } => ("exited", exit_code, signal),
            TerminalState::Restorable => ("restorable", None, None),
        };
        Self {
            terminal_id: info.terminal_ref.terminal_id.0,
            incarnation: info.terminal_ref.incarnation.0,
            cols: info.cols,
            rows: info.rows,
            state,
            exit_code,
            signal,
            title: info.title.clone(),
            created_at_ms: info.created_at_ms,
        }
    }
}

fn parse_kv_pairs(items: &[String], flag: &str) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some((k, v)) = item.split_once('=') else {
            return Err(format!("{flag} expects KEY=VALUE, got `{item}`"));
        };
        if k.is_empty() {
            return Err(format!("{flag} key cannot be empty in `{item}`"));
        }
        out.push((k.to_string(), v.to_string()));
    }
    Ok(out)
}

fn parse_signal_kind(raw: &str) -> Result<SignalKind, String> {
    let upper = raw.trim().to_ascii_uppercase();
    let stripped = upper.strip_prefix("SIG").unwrap_or(&upper);
    match stripped {
        "INT" => Ok(SignalKind::SigInt),
        "TERM" => Ok(SignalKind::SigTerm),
        "KILL" => Ok(SignalKind::SigKill),
        "HUP" => Ok(SignalKind::SigHup),
        "QUIT" => Ok(SignalKind::SigQuit),
        "STOP" => Ok(SignalKind::SigStop),
        "CONT" => Ok(SignalKind::SigCont),
        "USR1" => Ok(SignalKind::SigUsr1),
        "USR2" => Ok(SignalKind::SigUsr2),
        other => {
            if let Ok(num) = other.parse::<u32>() {
                Ok(SignalKind::Raw(num))
            } else {
                Err(format!("unknown signal `{raw}`"))
            }
        }
    }
}

fn write_stdout_line(text: &str) -> Result<(), String> {
    let mut out = io::stdout().lock();
    match writeln!(out, "{text}") {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(err) => Err(format!("stdout write failed: {err}")),
    }
}

fn format_state(state: TerminalState) -> String {
    match state {
        TerminalState::Running => "running".into(),
        TerminalState::Exited {
            exit_code: Some(c), ..
        } => format!("exited(code={c})"),
        TerminalState::Exited {
            signal: Some(s), ..
        } => format!("exited(sig={s})"),
        TerminalState::Exited {
            exit_code: None,
            signal: None,
        } => "exited".into(),
        TerminalState::Restorable => "restorable".into(),
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("hexomux: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode, String> {
    match cli.command {
        Commands::Daemon {
            manifest,
            no_manifest,
            state_dir,
            max_frame_payload,
            default_fps,
            shards,
        } => {
            let socket_path = cli
                .socket
                .or_else(|| state_dir.as_ref().map(|d| d.join("hexomux.sock")))
                .unwrap_or_else(default_socket_path);
            let manifest_path = if no_manifest {
                None
            } else {
                Some(
                    manifest
                        .or_else(|| state_dir.as_ref().map(|d| d.join("manifest.json")))
                        .unwrap_or_else(default_manifest_path),
                )
            };
            let mut cfg = DaemonConfig::new(socket_path);
            cfg.manifest_path = manifest_path;
            if let Some(m) = max_frame_payload {
                cfg.max_frame_payload_len = m;
            }
            cfg.default_fps = default_fps.max(1);
            if let Some(s) = shards {
                cfg.num_shards = s.max(1);
            }

            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .map_err(|e| format!("failed to start runtime: {e}"))?;
            rt.block_on(run_daemon_foreground(cfg))
                .map_err(|e| format!("daemon error: {e}"))?;
            Ok(ExitCode::SUCCESS)
        }

        Commands::Ping => {
            let socket = cli.socket.unwrap_or_else(default_socket_path);
            let mut client =
                HexomuxClient::connect(&socket, "hexomux-cli").map_err(|e| e.to_string())?;
            let rtt = client.ping().map_err(|e| e.to_string())?;
            println!(
                "pong server={} version={} rtt_us={}",
                client.welcome().server_name,
                client.welcome().negotiated_version,
                rtt.as_micros()
            );
            Ok(ExitCode::SUCCESS)
        }

        Commands::Create {
            cols,
            rows,
            cwd,
            envs,
            labels,
            json,
            command,
        } => {
            let socket = cli.socket.unwrap_or_else(default_socket_path);
            let mut env_pairs = parse_kv_pairs(&envs, "--env")?;
            for (k, v) in parse_kv_pairs(&labels, "--label")? {
                env_pairs.push((format!("{LABEL_ENV_PREFIX}{k}"), v));
            }
            let mut client =
                HexomuxClient::connect(&socket, "hexomux-cli").map_err(|e| e.to_string())?;
            let info = client
                .create_terminal(cols, rows, command, cwd, env_pairs)
                .map_err(|e| e.to_string())?;
            if json {
                let text = serde_json::to_string_pretty(&JsonTerminal::from(&info))
                    .map_err(|e| e.to_string())?;
                println!("{text}");
            } else {
                println!(
                    "{} {} {}x{} {}",
                    info.terminal_ref.terminal_id.0,
                    info.terminal_ref.incarnation.0,
                    info.cols,
                    info.rows,
                    format_state(info.state)
                );
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::List { json } => {
            let socket = cli.socket.unwrap_or_else(default_socket_path);
            let mut client =
                HexomuxClient::connect(&socket, "hexomux-cli").map_err(|e| e.to_string())?;
            let terminals = client.list_terminals().map_err(|e| e.to_string())?;
            if json {
                let items: Vec<JsonTerminal> = terminals.iter().map(JsonTerminal::from).collect();
                let text = serde_json::to_string_pretty(&items).map_err(|e| e.to_string())?;
                println!("{text}");
            } else if terminals.is_empty() {
                println!("(no terminals)");
            } else {
                println!(
                    "{:<10} {:<5} {:<20} {:<10} TITLE",
                    "ID", "INC", "STATE", "SIZE"
                );
                for t in terminals {
                    println!(
                        "{:<10} {:<5} {:<20} {:<10} {}",
                        t.terminal_ref.terminal_id.0,
                        t.terminal_ref.incarnation.0,
                        format_state(t.state),
                        format!("{}x{}", t.cols, t.rows),
                        t.title
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::Attach {
            terminal_id,
            incarnation,
            detach_key,
            read_only,
            no_resize,
            fps,
            max_frames,
        } => {
            let socket = cli.socket.unwrap_or_else(default_socket_path);
            let detach_byte = parse_detach_key(&detach_key)?;
            run_attach(
                &socket,
                AttachOptions {
                    terminal_id: TerminalId(terminal_id),
                    incarnation: incarnation.map(Incarnation),
                    detach_byte,
                    read_only,
                    no_resize,
                    max_fps: fps,
                    max_frames,
                },
            )
            .map_err(|e| e.to_string())?;
            Ok(ExitCode::SUCCESS)
        }

        Commands::Detach { terminal_id } => {
            let socket = cli.socket.unwrap_or_else(default_socket_path);
            let count = detach_local_clients(&socket, TerminalId(terminal_id))
                .map_err(|e| format!("failed to detach local attach clients: {e}"))?;
            // Confirm terminal exists and remains untouched in daemon
            let mut client =
                HexomuxClient::connect(&socket, "hexomux-cli").map_err(|e| e.to_string())?;
            let list = client.list_terminals().map_err(|e| e.to_string())?;
            let info = list
                .into_iter()
                .find(|t| t.terminal_ref.terminal_id == TerminalId(terminal_id))
                .ok_or_else(|| format!("terminal {terminal_id} not found"))?;
            println!(
                "detached {count} client(s) from terminal {} (state={})",
                terminal_id,
                format_state(info.state)
            );
            Ok(ExitCode::SUCCESS)
        }

        Commands::Signal {
            terminal_id,
            signal,
            incarnation,
        } => {
            let socket = cli.socket.unwrap_or_else(default_socket_path);
            let sig = parse_signal_kind(&signal)?;
            let mut client =
                HexomuxClient::connect(&socket, "hexomux-cli").map_err(|e| e.to_string())?;
            let tref = client
                .resolve_ref(TerminalId(terminal_id), incarnation.map(Incarnation))
                .map_err(|e| e.to_string())?;
            client
                .signal_terminal(tref, sig)
                .map_err(|e| e.to_string())?;
            Ok(ExitCode::SUCCESS)
        }

        Commands::Send {
            terminal_id,
            text,
            incarnation,
            stdin,
            keys,
            paste,
            paste_file,
            raw_hex,
            enter,
        } => {
            if text.is_none()
                && !stdin
                && keys.is_empty()
                && paste.is_none()
                && paste_file.is_none()
                && raw_hex.is_none()
                && !enter
            {
                return Err(
                    "nothing to send (provide TEXT, --stdin, --key, --paste, --paste-file, --raw-hex, or --enter)"
                        .into(),
                );
            }

            let parsed_keys: Vec<(KeyCode, Modifiers)> = keys
                .iter()
                .map(|k| parse_key_spec(k))
                .collect::<Result<_, _>>()?;
            let raw_bytes = match raw_hex {
                Some(ref h) => Some(parse_hex_bytes(h)?),
                None => None,
            };
            let stdin_text = if stdin {
                let mut s = String::new();
                io::stdin()
                    .read_to_string(&mut s)
                    .map_err(|e| format!("failed to read stdin: {e}"))?;
                Some(s)
            } else {
                None
            };
            let file_paste = match paste_file {
                Some(ref p) if p.as_os_str() == "-" => {
                    let mut buf = Vec::new();
                    io::stdin()
                        .read_to_end(&mut buf)
                        .map_err(|e| format!("failed to read paste bytes from stdin: {e}"))?;
                    Some(buf)
                }
                Some(ref p) => Some(
                    fs::read(p)
                        .map_err(|e| format!("failed to read paste file {}: {e}", p.display()))?,
                ),
                None => None,
            };

            let socket = cli.socket.unwrap_or_else(default_socket_path);
            let mut client =
                HexomuxClient::connect(&socket, "hexomux-cli-send").map_err(|e| e.to_string())?;
            let tref = client
                .resolve_ref(TerminalId(terminal_id), incarnation.map(Incarnation))
                .map_err(|e| e.to_string())?;

            if let Some(t) = text {
                client.send_input_text(tref, t).map_err(|e| e.to_string())?;
            }
            if let Some(t) = stdin_text {
                client.send_input_text(tref, t).map_err(|e| e.to_string())?;
            }
            if let Some(p) = paste {
                client
                    .send_input_paste(tref, p.into_bytes())
                    .map_err(|e| e.to_string())?;
            }
            if let Some(data) = file_paste {
                client
                    .send_input_paste(tref, data)
                    .map_err(|e| e.to_string())?;
            }
            if let Some(bytes) = raw_bytes {
                client
                    .send_input_raw(tref, bytes)
                    .map_err(|e| e.to_string())?;
            }
            for (key, mods) in parsed_keys {
                client
                    .send_input_key(tref, key, mods, KeyEventKind::Press)
                    .map_err(|e| e.to_string())?;
            }
            if enter {
                client
                    .send_input_key(tref, KeyCode::Enter, Modifiers::NONE, KeyEventKind::Press)
                    .map_err(|e| e.to_string())?;
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::Capture {
            terminal_id,
            incarnation,
            ansi,
            json,
        } => {
            let socket = cli.socket.unwrap_or_else(default_socket_path);
            let mut client = HexomuxClient::connect(&socket, "hexomux-cli-capture")
                .map_err(|e| e.to_string())?;
            let cap = client
                .capture_terminal(TerminalId(terminal_id), incarnation.map(Incarnation))
                .map_err(|e| e.to_string())?;

            if json {
                #[derive(Serialize)]
                struct JsonCursor {
                    col: u16,
                    row: u16,
                    visible: bool,
                    shape: &'static str,
                    blinking: bool,
                }
                #[derive(Serialize)]
                struct JsonCapture {
                    terminal_id: u64,
                    incarnation: u64,
                    frame_seq: u64,
                    cols: u16,
                    rows: u16,
                    screen: &'static str,
                    cursor: JsonCursor,
                    modes: u32,
                    title: String,
                    scrollback_lines: u32,
                    lines: Vec<String>,
                    text: String,
                }
                let shape = match cap.cursor.shape {
                    CursorShape::Block => "block",
                    CursorShape::Underline => "underline",
                    CursorShape::Bar => "bar",
                    CursorShape::HollowBlock => "hollow_block",
                };
                let screen = match cap.screen {
                    ScreenKind::Normal => "normal",
                    ScreenKind::Alternate => "alternate",
                };
                let payload = JsonCapture {
                    terminal_id: cap.terminal_ref.terminal_id.0,
                    incarnation: cap.terminal_ref.incarnation.0,
                    frame_seq: cap.frame_seq,
                    cols: cap.cols,
                    rows: cap.rows,
                    screen,
                    cursor: JsonCursor {
                        col: cap.cursor.col,
                        row: cap.cursor.row,
                        visible: cap.cursor.visible,
                        shape,
                        blinking: cap.cursor.blinking,
                    },
                    modes: cap.modes.0,
                    title: cap.title.clone(),
                    scrollback_lines: cap.scrollback_lines,
                    lines: cap.plain_lines(),
                    text: cap.plain_text(),
                };
                let out = serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?;
                write_stdout_line(&out)?;
            } else if ansi {
                write_stdout_line(&cap.ansi_text())?;
            } else {
                write_stdout_line(&cap.plain_text())?;
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::Wait {
            terminal_id,
            incarnation,
            text,
            timeout_ms,
            json,
        } => {
            let socket = cli.socket.unwrap_or_else(default_socket_path);
            let mut client =
                HexomuxClient::connect(&socket, "hexomux-cli").map_err(|e| e.to_string())?;

            if let Some(needle) = text {
                let timeout = timeout_ms.map(|ms| Duration::from_millis(u64::from(ms)));
                let outcome = client
                    .wait_for_text(
                        TerminalId(terminal_id),
                        incarnation.map(Incarnation),
                        &needle,
                        timeout,
                    )
                    .map_err(|e| e.to_string())?;

                #[derive(Serialize)]
                struct JsonWaitText {
                    terminal_id: u64,
                    incarnation: u64,
                    status: &'static str,
                    matched: bool,
                    exit_code: Option<i32>,
                    signal: Option<u32>,
                }

                let (tref, label, matched, exit_code, signal, cli_code) = match outcome {
                    WaitTextOutcome::Matched(cap) => (
                        cap.terminal_ref,
                        "matched",
                        true,
                        None,
                        None,
                        ExitCode::SUCCESS,
                    ),
                    WaitTextOutcome::Exited {
                        terminal_ref,
                        exit_code,
                        signal,
                    } => (
                        terminal_ref,
                        "exited",
                        false,
                        exit_code,
                        signal,
                        ExitCode::FAILURE,
                    ),
                    WaitTextOutcome::TimedOut { terminal_ref } => (
                        terminal_ref,
                        "timed_out",
                        false,
                        None,
                        None,
                        ExitCode::from(124),
                    ),
                };

                if json {
                    let out = serde_json::to_string_pretty(&JsonWaitText {
                        terminal_id: tref.terminal_id.0,
                        incarnation: tref.incarnation.0,
                        status: label,
                        matched,
                        exit_code,
                        signal,
                    })
                    .map_err(|e| e.to_string())?;
                    println!("{out}");
                } else {
                    println!("{label}");
                }
                return Ok(cli_code);
            }

            let tref = client
                .resolve_ref(TerminalId(terminal_id), incarnation.map(Incarnation))
                .map_err(|e| e.to_string())?;
            let status = client
                .wait_terminal(tref, timeout_ms.unwrap_or(u32::MAX))
                .map_err(|e| e.to_string())?;

            #[derive(Serialize)]
            struct JsonWait {
                terminal_id: u64,
                incarnation: u64,
                status: &'static str,
                exit_code: Option<i32>,
                signal: Option<u32>,
            }

            let (label, exit_code, signal, cli_code) = match status {
                WaitStatus::Running => ("running", None, None, ExitCode::SUCCESS),
                WaitStatus::TimedOut => ("timed_out", None, None, ExitCode::from(124)),
                WaitStatus::Exited { exit_code, signal } => {
                    ("exited", exit_code, signal, ExitCode::SUCCESS)
                }
            };
            if json {
                let text = serde_json::to_string_pretty(&JsonWait {
                    terminal_id: tref.terminal_id.0,
                    incarnation: tref.incarnation.0,
                    status: label,
                    exit_code,
                    signal,
                })
                .map_err(|e| e.to_string())?;
                println!("{text}");
            } else {
                match status {
                    WaitStatus::Running => println!("running"),
                    WaitStatus::TimedOut => println!("timed_out"),
                    WaitStatus::Exited {
                        exit_code: Some(c), ..
                    } => println!("exited code={c}"),
                    WaitStatus::Exited {
                        signal: Some(s), ..
                    } => println!("exited signal={s}"),
                    WaitStatus::Exited {
                        exit_code: None,
                        signal: None,
                    } => println!("exited"),
                }
            }
            Ok(cli_code)
        }

        Commands::Respawn {
            terminal_id,
            incarnation,
            cwd,
            envs,
            labels,
            json,
            command,
        } => {
            let socket = cli.socket.unwrap_or_else(default_socket_path);
            let mut env_pairs = parse_kv_pairs(&envs, "--env")?;
            for (k, v) in parse_kv_pairs(&labels, "--label")? {
                env_pairs.push((format!("{LABEL_ENV_PREFIX}{k}"), v));
            }
            let mut client =
                HexomuxClient::connect(&socket, "hexomux-cli").map_err(|e| e.to_string())?;
            let tref = client
                .resolve_ref(TerminalId(terminal_id), incarnation.map(Incarnation))
                .map_err(|e| e.to_string())?;
            let info = client
                .respawn_terminal(tref, command, cwd, env_pairs)
                .map_err(|e| e.to_string())?;
            if json {
                let text = serde_json::to_string_pretty(&JsonTerminal::from(&info))
                    .map_err(|e| e.to_string())?;
                println!("{text}");
            } else {
                println!(
                    "{} {} {}x{} {}",
                    info.terminal_ref.terminal_id.0,
                    info.terminal_ref.incarnation.0,
                    info.cols,
                    info.rows,
                    format_state(info.state)
                );
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::Close {
            terminal_id,
            incarnation,
            force,
        } => {
            let socket = cli.socket.unwrap_or_else(default_socket_path);
            let mut client =
                HexomuxClient::connect(&socket, "hexomux-cli").map_err(|e| e.to_string())?;
            let tref = client
                .resolve_ref(TerminalId(terminal_id), incarnation.map(Incarnation))
                .map_err(|e| e.to_string())?;
            client
                .close_terminal(tref, force)
                .map_err(|e| e.to_string())?;
            Ok(ExitCode::SUCCESS)
        }
    }
}
