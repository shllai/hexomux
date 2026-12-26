use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use hexomux_oracle::{run_suite, OracleConfig};

fn find_sibling_bin(name: &str) -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join(name);
            if candidate.exists() {
                return candidate;
            }
            if let Some(parent) = dir.parent() {
                let candidate2 = parent.join(name);
                if candidate2.exists() {
                    return candidate2;
                }
            }
        }
    }
    PathBuf::from(name)
}

fn parse_args() -> Result<Option<OracleConfig>, String> {
    let mut daemon_bin: Option<PathBuf> = None;
    let mut cli_bin: Option<PathBuf> = None;
    let mut filter: Option<String> = None;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                eprintln!(
                    "hexomux-oracle — Independent headless differential verification suite\n\n\
                     USAGE:\n  hexomux-oracle [--daemon-bin PATH] [--cli-bin PATH] [--filter SUBSTR]"
                );
                return Ok(None);
            }
            "--daemon-bin" => {
                let v = args
                    .next()
                    .ok_or_else(|| "--daemon-bin requires a path".to_string())?;
                daemon_bin = Some(PathBuf::from(v));
            }
            "--cli-bin" => {
                let v = args
                    .next()
                    .ok_or_else(|| "--cli-bin requires a path".to_string())?;
                cli_bin = Some(PathBuf::from(v));
            }
            "--filter" => {
                let v = args
                    .next()
                    .ok_or_else(|| "--filter requires a substring".to_string())?;
                filter = Some(v);
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
    }

    Ok(Some(OracleConfig {
        daemon_bin: daemon_bin.unwrap_or_else(|| find_sibling_bin("hexomuxd")),
        cli_bin: cli_bin.unwrap_or_else(|| find_sibling_bin("hexomux")),
        filter,
    }))
}

fn main() -> ExitCode {
    let cfg = match parse_args() {
        Ok(Some(cfg)) => cfg,
        Ok(None) => return ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("hexomux-oracle: {err}");
            return ExitCode::from(2);
        }
    };

    let t0 = Instant::now();
    println!(
        "hexomux-oracle: daemon={} cli={}",
        cfg.daemon_bin.display(),
        cfg.cli_bin.display()
    );

    let outcomes = run_suite(&cfg);
    let mut failed = 0usize;
    for outcome in &outcomes {
        let ms = outcome.elapsed.as_millis();
        match &outcome.result {
            Ok(detail) => {
                println!("  [PASS] {:<42} ({ms:>4} ms) — {detail}", outcome.name);
            }
            Err(err) => {
                failed += 1;
                eprintln!("  [FAIL] {:<42} ({ms:>4} ms) — {err}", outcome.name);
            }
        }
    }

    println!(
        "hexomux-oracle: {}/{} passed in {:.2}s",
        outcomes.len() - failed,
        outcomes.len(),
        t0.elapsed().as_secs_f64()
    );

    if failed == 0 && !outcomes.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
