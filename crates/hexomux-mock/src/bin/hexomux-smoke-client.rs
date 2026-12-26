use std::path::PathBuf;
use std::time::Duration;

use hexomux_mock::client::{run_smoke_client, SmokeClientConfig};

fn default_socket_path() -> PathBuf {
    if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
        PathBuf::from(dir).join("hexomux").join("mock.sock")
    } else {
        let user = std::env::var("USER").unwrap_or_else(|_| "user".into());
        PathBuf::from(format!("/tmp/hexomux-{user}/mock.sock"))
    }
}

fn print_usage() {
    eprintln!(
        "hexomux-smoke-client — standalone Wire Protocol v1 smoke decoder client\n\
         \n\
         USAGE:\n\
         \thexomux-smoke-client [OPTIONS]\n\
         \n\
         OPTIONS:\n\
         \t--socket <PATH>          Unix domain socket path\n\
         \t--frames <N>             Minimum grid frames to decode and verify (default: 32)\n\
         \t--limit <N>              Max terminals to subscribe to (0 = all; default: 0)\n\
         \t--max-frame-bytes <U32>  Requested max frame payload bytes\n\
         \t--timeout-secs <U64>     I/O and run timeout in seconds (default: 10)\n\
         \t-h, --help               Print this help message"
    );
}

fn main() {
    let mut cfg = SmokeClientConfig::new(default_socket_path());
    let mut args = std::env::args().skip(1);

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print_usage();
                return;
            }
            "--socket" => {
                let Some(v) = args.next() else {
                    eprintln!("missing value for --socket");
                    std::process::exit(2);
                };
                cfg.socket_path = PathBuf::from(v);
            }
            "--frames" => {
                let Some(v) = args.next() else {
                    eprintln!("missing value for --frames");
                    std::process::exit(2);
                };
                cfg.target_grid_frames = v.parse().unwrap_or_else(|_| {
                    eprintln!("invalid --frames value: {v}");
                    std::process::exit(2);
                });
            }
            "--limit" => {
                let Some(v) = args.next() else {
                    eprintln!("missing value for --limit");
                    std::process::exit(2);
                };
                cfg.subscribe_limit = v.parse().unwrap_or_else(|_| {
                    eprintln!("invalid --limit value: {v}");
                    std::process::exit(2);
                });
            }
            "--max-frame-bytes" => {
                let Some(v) = args.next() else {
                    eprintln!("missing value for --max-frame-bytes");
                    std::process::exit(2);
                };
                cfg.max_frame_payload_len = v.parse().unwrap_or_else(|_| {
                    eprintln!("invalid --max-frame-bytes value: {v}");
                    std::process::exit(2);
                });
            }
            "--timeout-secs" => {
                let Some(v) = args.next() else {
                    eprintln!("missing value for --timeout-secs");
                    std::process::exit(2);
                };
                let secs: u64 = v.parse().unwrap_or_else(|_| {
                    eprintln!("invalid --timeout-secs value: {v}");
                    std::process::exit(2);
                });
                cfg.timeout = Duration::from_secs(secs.max(1));
            }
            other => {
                eprintln!("unknown argument: {other}");
                print_usage();
                std::process::exit(2);
            }
        }
    }

    match run_smoke_client(&cfg) {
        Ok(report) => {
            println!(
                "SMOKE OK: server={} proto=v{} caps=0x{:x} max_frame={}B listed={} subscribed={} snapped={} snapshots={} updates={} scrollback_rows={} ping_rtt={}us",
                report.server_name,
                report.negotiated_version,
                report.negotiated_capabilities.0,
                report.negotiated_max_frame_payload,
                report.terminals_listed,
                report.terminals_subscribed,
                report.unique_terminals_snapped,
                report.snapshots_received,
                report.updates_received,
                report.scrollback_rows_read,
                report.ping_rtt_us,
            );
        }
        Err(err) => {
            eprintln!("SMOKE FAILED: {err}");
            std::process::exit(1);
        }
    }
}
