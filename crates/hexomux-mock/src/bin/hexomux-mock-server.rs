use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use hexomux_mock::server::{MockServer, MockServerConfig};
use hexomux_proto::DEFAULT_MAX_FRAME_PAYLOAD_LEN;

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
        "hexomux-mock-server — standalone HexoMux Wire Protocol v1 mock server\n\
         \n\
         USAGE:\n\
         \thexomux-mock-server [OPTIONS]\n\
         \n\
         OPTIONS:\n\
         \t--socket <PATH>          Unix domain socket path (default: $XDG_RUNTIME_DIR/hexomux/mock.sock)\n\
         \t--terminals <N>          Number of synthetic terminals (e.g. 1, 16, 64, 100, 256; default: 16)\n\
         \t--fps <RATE>             Synthetic update rate in Hz (default: 30)\n\
         \t--cols <COLS>            Terminal width in columns (default: 80)\n\
         \t--rows <ROWS>            Terminal height in rows (default: 24)\n\
         \t--seed <U64>             Deterministic pattern seed (default: 1)\n\
         \t--max-frame-bytes <U32>  Max wire frame payload bytes (default: {DEFAULT_MAX_FRAME_PAYLOAD_LEN})\n\
         \t-h, --help               Print this help message"
    );
}

fn main() {
    let mut cfg = MockServerConfig::new(default_socket_path());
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
            "--terminals" => {
                let Some(v) = args.next() else {
                    eprintln!("missing value for --terminals");
                    std::process::exit(2);
                };
                cfg.initial_terminals = v.parse().unwrap_or_else(|_| {
                    eprintln!("invalid --terminals value: {v}");
                    std::process::exit(2);
                });
            }
            "--fps" => {
                let Some(v) = args.next() else {
                    eprintln!("missing value for --fps");
                    std::process::exit(2);
                };
                cfg.fps = v.parse().unwrap_or_else(|_| {
                    eprintln!("invalid --fps value: {v}");
                    std::process::exit(2);
                });
            }
            "--cols" => {
                let Some(v) = args.next() else {
                    eprintln!("missing value for --cols");
                    std::process::exit(2);
                };
                cfg.cols = v.parse().unwrap_or_else(|_| {
                    eprintln!("invalid --cols value: {v}");
                    std::process::exit(2);
                });
            }
            "--rows" => {
                let Some(v) = args.next() else {
                    eprintln!("missing value for --rows");
                    std::process::exit(2);
                };
                cfg.rows = v.parse().unwrap_or_else(|_| {
                    eprintln!("invalid --rows value: {v}");
                    std::process::exit(2);
                });
            }
            "--seed" => {
                let Some(v) = args.next() else {
                    eprintln!("missing value for --seed");
                    std::process::exit(2);
                };
                cfg.seed = v.parse().unwrap_or_else(|_| {
                    eprintln!("invalid --seed value: {v}");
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
            other => {
                eprintln!("unknown argument: {other}");
                print_usage();
                std::process::exit(2);
            }
        }
    }

    let socket_display = cfg.socket_path.display().to_string();
    let count = cfg.initial_terminals;
    let fps = cfg.fps;
    let cols = cfg.cols;
    let rows = cfg.rows;

    let _server = match MockServer::start(cfg) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("failed to start hexomux-mock-server: {err}");
            std::process::exit(1);
        }
    };

    println!(
        "hexomux-mock-server listening on {socket_display} (terminals={count}, grid={cols}x{rows}, fps={fps}, proto=v1)"
    );

    loop {
        thread::sleep(Duration::from_secs(3600));
    }
}
