use std::path::PathBuf;
use std::process::ExitCode;

use hexomux_daemon::{
    default_manifest_path, default_socket_path, run_daemon_foreground, DaemonConfig,
};
use hexomux_proto::{DEFAULT_MAX_FRAME_PAYLOAD_LEN, MAX_FRAME_PAYLOAD_LEN, MIN_FRAME_PAYLOAD_LEN};

fn print_help() {
    eprintln!(
        "hexomuxd — Standalone HexoMux terminal multiplexer daemon\n\n\
         USAGE:\n  hexomuxd [OPTIONS]\n\n\
         OPTIONS:\n\
           --socket <PATH>             Unix domain socket path (env: HEXOMUX_SOCKET)\n\
           --manifest <PATH>           Plain-JSON manifest path (env: HEXOMUX_MANIFEST)\n\
           --no-manifest               Disable manifest persistence (ephemeral daemon)\n\
           --state-dir <DIR>           Put both hexomux.sock and manifest.json inside <DIR>\n\
           --max-frame-payload <BYTES> Wire frame payload ceiling ({MIN_FRAME_PAYLOAD_LEN}..={MAX_FRAME_PAYLOAD_LEN}, default {DEFAULT_MAX_FRAME_PAYLOAD_LEN})\n\
           --default-fps <N>           Default subscription frame rate cap (default 60)\n\
           --shards <N>                Number of !Send libghostty-vt worker shards\n\
           --max-scrollback-lines <N>  Maximum scrollback lines per terminal (default 10000)\n\
           --max-scrollback-bytes <N>  Maximum scrollback memory in bytes per terminal (default 16 MiB)\n\
           -h, --help                  Show this help"
    );
}

fn parse_args() -> Result<Option<DaemonConfig>, String> {
    let mut socket: Option<PathBuf> = None;
    let mut manifest: Option<PathBuf> = None;
    let mut no_manifest = false;
    let mut state_dir: Option<PathBuf> = None;
    let mut max_frame_payload: Option<u32> = None;
    let mut default_fps: Option<u16> = None;
    let mut shards: Option<usize> = None;
    let mut max_scrollback_lines: Option<usize> = None;
    let mut max_scrollback_bytes: Option<usize> = None;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print_help();
                return Ok(None);
            }
            "--socket" => {
                let v = args
                    .next()
                    .ok_or_else(|| "--socket requires a path".to_string())?;
                socket = Some(PathBuf::from(v));
            }
            "--manifest" => {
                let v = args
                    .next()
                    .ok_or_else(|| "--manifest requires a path".to_string())?;
                manifest = Some(PathBuf::from(v));
            }
            "--no-manifest" => {
                no_manifest = true;
            }
            "--state-dir" => {
                let v = args
                    .next()
                    .ok_or_else(|| "--state-dir requires a directory path".to_string())?;
                state_dir = Some(PathBuf::from(v));
            }
            "--max-frame-payload" => {
                let v = args
                    .next()
                    .ok_or_else(|| "--max-frame-payload requires a byte count".to_string())?;
                let parsed: u32 = v
                    .parse()
                    .map_err(|_| format!("invalid --max-frame-payload `{v}`"))?;
                max_frame_payload = Some(parsed);
            }
            "--default-fps" => {
                let v = args
                    .next()
                    .ok_or_else(|| "--default-fps requires a number".to_string())?;
                let parsed: u16 = v
                    .parse()
                    .map_err(|_| format!("invalid --default-fps `{v}`"))?;
                default_fps = Some(parsed);
            }
            "--shards" => {
                let v = args
                    .next()
                    .ok_or_else(|| "--shards requires a positive integer".to_string())?;
                let parsed: usize = v.parse().map_err(|_| format!("invalid --shards `{v}`"))?;
                shards = Some(parsed.max(1));
            }
            "--max-scrollback-lines" => {
                let v = args
                    .next()
                    .ok_or_else(|| "--max-scrollback-lines requires a line count".to_string())?;
                let parsed: usize = v
                    .parse()
                    .map_err(|_| format!("invalid --max-scrollback-lines `{v}`"))?;
                max_scrollback_lines = Some(parsed);
            }
            "--max-scrollback-bytes" => {
                let v = args
                    .next()
                    .ok_or_else(|| "--max-scrollback-bytes requires a byte count".to_string())?;
                let parsed: usize = v
                    .parse()
                    .map_err(|_| format!("invalid --max-scrollback-bytes `{v}`"))?;
                max_scrollback_bytes = Some(parsed);
            }
            other => {
                return Err(format!("unknown argument `{other}` (use --help)"));
            }
        }
    }

    let socket_path = socket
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
    if let Some(fps) = default_fps {
        cfg.default_fps = fps.max(1);
    }
    if let Some(s) = shards {
        cfg.num_shards = s;
    }
    if let Some(lines) = max_scrollback_lines {
        cfg.scrollback_limits.max_lines = Some(lines);
    }
    if let Some(bytes) = max_scrollback_bytes {
        cfg.scrollback_limits.max_bytes = bytes;
    }
    Ok(Some(cfg))
}

fn main() -> ExitCode {
    let cfg = match parse_args() {
        Ok(Some(cfg)) => cfg,
        Ok(None) => return ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("hexomuxd: {err}");
            return ExitCode::from(2);
        }
    };

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("hexomuxd: failed to create Tokio runtime: {err}");
            return ExitCode::FAILURE;
        }
    };

    match rt.block_on(run_daemon_foreground(cfg)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("hexomuxd: {err}");
            ExitCode::FAILURE
        }
    }
}
