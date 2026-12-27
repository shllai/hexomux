//! Standalone HexoMux terminal multiplexer daemon (`hexomuxd`).
//!
//! Owns PTYs and child processes directly on sharded `!Send` Tokio `LocalSet` workers backed by
//! `libghostty-vt`, persists a plain-JSON restorable terminal manifest atomically on disk, and
//! streams Wire Protocol v1 (`HMXP`) atomic `GRID_SNAPSHOT` and dirty-row `GRID_UPDATE` frames.

pub mod manifest;
pub mod proc_info;
pub mod scheduler;
pub mod server;
pub mod shard;
pub mod vt;

pub use manifest::{
    filter_env_for_manifest, is_secret_env_key, split_labels_from_env, split_spawn_env, Manifest,
    SplitSpawnEnv, TerminalDescriptor, ENV_INCARNATION, ENV_SOCKET, ENV_TERMINAL_ID,
    EPHEMERAL_ENV_KEY, LABEL_ENV_PREFIX, MANIFEST_SCHEMA_VERSION,
};
pub use scheduler::{BackpressureConfig, SchedulerMetricsSnapshot};
pub use server::{
    run_daemon_foreground, spawn_daemon, DaemonConfig, DaemonHandle, SERVER_CAPABILITIES,
};
pub use shard::ScrollbackLimits;

/// Default same-user Unix socket path (`${XDG_RUNTIME_DIR:-/tmp}/hexomux-<uid>/hexomux.sock`).
pub fn default_socket_path() -> std::path::PathBuf {
    if let Ok(path) = std::env::var("HEXOMUX_SOCKET") {
        if !path.is_empty() {
            return std::path::PathBuf::from(path);
        }
    }
    let uid = rustix::process::geteuid().as_raw();
    let base = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp"));
    base.join(format!("hexomux-{uid}")).join("hexomux.sock")
}

/// Default plain-JSON manifest path (`${XDG_STATE_HOME:-$HOME/.local/state}/hexomux/manifest.json`).
pub fn default_manifest_path() -> std::path::PathBuf {
    if let Ok(path) = std::env::var("HEXOMUX_MANIFEST") {
        if !path.is_empty() {
            return std::path::PathBuf::from(path);
        }
    }
    if let Ok(state_home) = std::env::var("XDG_STATE_HOME") {
        if !state_home.is_empty() {
            return std::path::PathBuf::from(state_home)
                .join("hexomux")
                .join("manifest.json");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            return std::path::PathBuf::from(home)
                .join(".local")
                .join("state")
                .join("hexomux")
                .join("manifest.json");
        }
    }
    let uid = rustix::process::geteuid().as_raw();
    std::path::PathBuf::from("/tmp")
        .join(format!("hexomux-{uid}"))
        .join("manifest.json")
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
