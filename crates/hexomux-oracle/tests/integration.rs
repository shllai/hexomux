use std::path::PathBuf;
use std::process::Command;

use hexomux_oracle::{run_suite, OracleConfig};

fn find_target_profile_dir() -> (PathBuf, bool) {
    let is_release = !cfg!(debug_assertions);
    let profile = if is_release { "release" } else { "debug" };

    if let Ok(target_dir) = std::env::var("CARGO_TARGET_DIR") {
        if !target_dir.is_empty() {
            return (PathBuf::from(target_dir).join(profile), is_release);
        }
    }

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root");
    (workspace_root.join("target").join(profile), is_release)
}

fn locate_workspace_bins() -> (PathBuf, PathBuf) {
    let (profile_dir, is_release) = find_target_profile_dir();
    let daemon_bin = profile_dir.join("hexomuxd");
    let cli_bin = profile_dir.join("hexomux");

    if !daemon_bin.exists() || !cli_bin.exists() {
        let mut cmd = Command::new(env!("CARGO"));
        cmd.args([
            "build",
            "-p",
            "hexomux-daemon",
            "--bin",
            "hexomuxd",
            "-p",
            "hexomux",
            "--bin",
            "hexomux",
        ]);
        if is_release {
            cmd.arg("--release");
        }
        let status = cmd.status().expect("cargo build hexomuxd hexomux");
        assert!(
            status.success(),
            "failed to build hexomuxd/hexomux binaries for oracle test"
        );
    }

    (daemon_bin, cli_bin)
}

#[test]
fn independent_headless_oracle_full_suite() {
    let (daemon_bin, cli_bin) = locate_workspace_bins();
    let cfg = OracleConfig {
        daemon_bin,
        cli_bin,
        filter: None,
    };
    let outcomes = run_suite(&cfg);
    assert!(!outcomes.is_empty(), "oracle suite ran 0 checks");

    let mut failures = Vec::new();
    for outcome in &outcomes {
        if let Err(ref err) = outcome.result {
            failures.push(format!("{}: {err}", outcome.name));
        }
    }
    assert!(
        failures.is_empty(),
        "independent headless oracle failures:\n{}",
        failures.join("\n")
    );
}
