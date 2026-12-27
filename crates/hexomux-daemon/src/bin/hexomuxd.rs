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
           --metrics-path <PATH>       Write scheduler & queue-peak JSON metrics on SIGUSR1 / shutdown\n\
           --per-client-staging-bytes <N> Per-client outbound staging byte ceiling\n\
           --total-staging-bytes <N>   Daemon-wide outbound staging byte ceiling\n\
           --stalled-timeout-ms <MS>   Disconnect stalled readers after <MS> unwritable ms\n\
           --manifest-exclude-env <P>  Exclude env name or prefix (e.g. FOO*) from manifest (repeatable)\n\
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
    let mut metrics_path: Option<PathBuf> = None;
    let mut per_client_staging: Option<usize> = None;
    let mut total_staging: Option<usize> = None;
    let mut stalled_timeout_ms: Option<u64> = None;
    let mut manifest_exclude_env: Vec<String> = Vec::new();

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
            "--metrics-path" => {
                let v = args
                    .next()
                    .ok_or_else(|| "--metrics-path requires a path".to_string())?;
                metrics_path = Some(PathBuf::from(v));
            }
            "--per-client-staging-bytes" => {
                let v = args.next().ok_or_else(|| {
                    "--per-client-staging-bytes requires a byte count".to_string()
                })?;
                let parsed: usize = v
                    .parse()
                    .map_err(|_| format!("invalid --per-client-staging-bytes `{v}`"))?;
                per_client_staging = Some(parsed);
            }
            "--total-staging-bytes" => {
                let v = args
                    .next()
                    .ok_or_else(|| "--total-staging-bytes requires a byte count".to_string())?;
                let parsed: usize = v
                    .parse()
                    .map_err(|_| format!("invalid --total-staging-bytes `{v}`"))?;
                total_staging = Some(parsed);
            }
            "--stalled-timeout-ms" => {
                let v = args
                    .next()
                    .ok_or_else(|| "--stalled-timeout-ms requires milliseconds".to_string())?;
                let parsed: u64 = v
                    .parse()
                    .map_err(|_| format!("invalid --stalled-timeout-ms `{v}`"))?;
                stalled_timeout_ms = Some(parsed.max(50));
            }
            "--manifest-exclude-env" => {
                let v = args.next().ok_or_else(|| {
                    "--manifest-exclude-env requires a name or prefix*".to_string()
                })?;
                if !v.is_empty() {
                    manifest_exclude_env.push(v);
                }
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
    cfg.metrics_path = metrics_path;
    if let Some(bytes) = per_client_staging {
        cfg.backpressure.per_client_staging_limit_bytes = bytes;
    }
    if let Some(bytes) = total_staging {
        cfg.backpressure.total_staging_limit_bytes = bytes;
    }
    if let Some(ms) = stalled_timeout_ms {
        cfg.backpressure.stalled_writer_timeout = std::time::Duration::from_millis(ms);
    }
    cfg.manifest_exclude_env = manifest_exclude_env;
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
