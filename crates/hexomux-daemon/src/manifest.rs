use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use hexomux_proto::{validate_grid_dims, Incarnation, TerminalId};
use serde::{Deserialize, Serialize};

/// Current on-disk JSON manifest schema version.
pub const MANIFEST_SCHEMA_VERSION: u32 = 1;

/// Reserved environment key prefix used to pass optional string labels over Wire Protocol v1
/// `TERMINAL_CREATE` / `TERMINAL_RESPAWN` without mutating the frozen wire contract.
pub const LABEL_ENV_PREFIX: &str = "HEXOMUX_LABEL_";

/// Reserved environment key listing comma-separated env var names (or `*` for all) that are
/// delivered to the spawned child PTY but excluded from persisted `manifest.json` descriptors.
pub const EPHEMERAL_ENV_KEY: &str = "HEXOMUX_EPHEMERAL_ENV";

/// Self-identity environment variables dynamically injected by `hexomuxd` into every spawned PTY.
pub const ENV_TERMINAL_ID: &str = "HEXOMUX_TERMINAL_ID";
pub const ENV_INCARNATION: &str = "HEXOMUX_INCARNATION";
pub const ENV_SOCKET: &str = "HEXOMUX_SOCKET";

/// Starting opaque terminal ID when no manifest exists yet.
pub const INITIAL_TERMINAL_ID: u64 = 1001;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Lightweight plain-JSON descriptor for one terminal instance.
///
/// Contains only process/terminal restoration metadata — no UI tabs, groups, panes, or layouts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalDescriptor {
    pub terminal_id: u64,
    pub incarnation: u64,
    pub cwd: String,
    pub argv: Vec<String>,
    #[serde(default)]
    pub env: Vec<(String, String)>,
    pub cols: u16,
    pub rows: u16,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub created_at_ms: u64,
}

impl TerminalDescriptor {
    pub fn id(&self) -> TerminalId {
        TerminalId(self.terminal_id)
    }

    pub fn inc(&self) -> Incarnation {
        Incarnation(self.incarnation)
    }
}

/// On-disk plain-JSON manifest of terminals owned by a `hexomuxd` instance.
///
/// On daemon restart, all persisted descriptors are loaded as *exited / restorable* and are never
/// silently launched on boot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub schema_version: u32,
    pub next_terminal_id: u64,
    #[serde(default)]
    pub terminals: Vec<TerminalDescriptor>,
}

impl Default for Manifest {
    fn default() -> Self {
        Self {
            schema_version: MANIFEST_SCHEMA_VERSION,
            next_terminal_id: INITIAL_TERMINAL_ID,
            terminals: Vec::new(),
        }
    }
}

impl Manifest {
    /// Load manifest from `path`. Returns an empty default manifest if `path` does not exist.
    pub fn load(path: &Path) -> io::Result<Self> {
        let bytes = match fs::read(path) {
            Ok(b) => b,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(err),
        };

        let mut manifest: Self = serde_json::from_slice(&bytes).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid manifest JSON at {}: {err}", path.display()),
            )
        })?;

        if manifest.schema_version != MANIFEST_SCHEMA_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "unsupported manifest schema_version {} (expected {})",
                    manifest.schema_version, MANIFEST_SCHEMA_VERSION
                ),
            ));
        }

        let mut max_id = INITIAL_TERMINAL_ID.saturating_sub(1);
        for desc in &manifest.terminals {
            validate_grid_dims(desc.cols, desc.rows).map_err(|err| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "invalid dims in manifest terminal {}: {err}",
                        desc.terminal_id
                    ),
                )
            })?;
            if desc.incarnation == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("terminal {} has incarnation 0", desc.terminal_id),
                ));
            }
            if desc.terminal_id > max_id {
                max_id = desc.terminal_id;
            }
        }
        if manifest.next_terminal_id <= max_id {
            manifest.next_terminal_id = max_id.saturating_add(1);
        }

        manifest.terminals.sort_by_key(|d| d.terminal_id);
        Ok(manifest)
    }

    /// Atomically persist the manifest as pretty-printed JSON (`0o600`) via temp file + fsync + rename.
    pub fn save_atomic(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() && !parent.exists() {
                fs::create_dir_all(parent)?;
                fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
            }
        }

        let serialized = serde_json::to_vec_pretty(self)
            .map_err(|err| io::Error::other(format!("failed to serialize manifest JSON: {err}")))?;

        let tmp_path = sibling_temp_path(path);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp_path)?;

        if let Err(err) = file
            .write_all(&serialized)
            .and_then(|()| file.write_all(b"\n"))
            .and_then(|()| file.sync_all())
        {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        drop(file);

        if let Err(err) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        // fsync the parent directory so the rename is durable across power loss/crash.
        let dir_path = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        let dir = fs::File::open(dir_path)?;
        dir.sync_all()?;
        Ok(())
    }

    pub fn upsert(&mut self, desc: TerminalDescriptor) {
        if self.next_terminal_id <= desc.terminal_id {
            self.next_terminal_id = desc.terminal_id.saturating_add(1);
        }
        if let Some(existing) = self
            .terminals
            .iter_mut()
            .find(|d| d.terminal_id == desc.terminal_id)
        {
            *existing = desc;
        } else {
            self.terminals.push(desc);
            self.terminals.sort_by_key(|d| d.terminal_id);
        }
    }

    pub fn remove(&mut self, terminal_id: u64) -> Option<TerminalDescriptor> {
        let pos = self
            .terminals
            .iter()
            .position(|d| d.terminal_id == terminal_id)?;
        Some(self.terminals.remove(pos))
    }

    pub fn get(&self, terminal_id: u64) -> Option<&TerminalDescriptor> {
        self.terminals.iter().find(|d| d.terminal_id == terminal_id)
    }

    pub fn alloc_terminal_id(&mut self) -> u64 {
        let id = self.next_terminal_id.max(INITIAL_TERMINAL_ID);
        self.next_terminal_id = id.saturating_add(1);
        id
    }
}

fn sibling_temp_path(path: &Path) -> PathBuf {
    let pid = std::process::id();
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("manifest.json");
    let tmp_name = format!(".{file_name}.tmp.{pid}.{seq}");
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    }
}

/// Split `HEXOMUX_LABEL_<key>=<value>` entries out of protocol `env` into a label map and
/// return the remaining child process environment pairs.
pub fn split_labels_from_env(
    env: Vec<(String, String)>,
) -> (Vec<(String, String)>, BTreeMap<String, String>) {
    let mut clean_env = Vec::with_capacity(env.len());
    let mut labels = BTreeMap::new();
    for (k, v) in env {
        if let Some(label_key) = k.strip_prefix(LABEL_ENV_PREFIX) {
            if !label_key.is_empty() {
                labels.insert(label_key.to_string(), v);
                continue;
            }
        }
        clean_env.push((k, v));
    }
    (clean_env, labels)
}

/// Return `true` if `key` matches a well-known secret/credential env var naming convention that
/// should not be persisted in plain-text `manifest.json`.
pub fn is_secret_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "SECRET"
            | "TOKEN"
            | "PASSWORD"
            | "PASSWD"
            | "API_KEY"
            | "PRIVATE_KEY"
            | "AUTHORIZATION"
            | "COOKIE"
            | "AUTH"
            | "CREDENTIALS"
    ) {
        return true;
    }
    const SECRET_SUFFIXES: &[&str] = &[
        "_SECRET",
        "_TOKEN",
        "_API_KEY",
        "_ACCESS_KEY",
        "_PRIVATE_KEY",
        "_PASSWORD",
        "_PASSWD",
        "_CREDENTIAL",
        "_CREDENTIALS",
        "_AUTH",
        "_AUTH_HEADER",
        "_COOKIE",
    ];
    SECRET_SUFFIXES.iter().any(|suf| upper.ends_with(suf))
}

/// Return `true` if `key` is a daemon-injected self-identity variable.
pub fn is_self_identity_env_key(key: &str) -> bool {
    matches!(key, ENV_TERMINAL_ID | ENV_INCARNATION | ENV_SOCKET)
}

/// Parsed result of splitting wire `env` into child-process env, manifest-persisted env, and labels.
pub struct SplitSpawnEnv {
    /// Environment pairs passed to the spawned child PTY (excludes `HEXOMUX_LABEL_*`,
    /// `HEXOMUX_EPHEMERAL_ENV`, and caller-supplied self-identity overrides).
    pub child_env: Vec<(String, String)>,
    /// Environment pairs safe to persist in `manifest.json` (additionally excludes ephemeral keys,
    /// built-in secret patterns, and daemon-configured exclude patterns).
    pub persisted_env: Vec<(String, String)>,
    /// Optional `HEXOMUX_LABEL_<key>=<value>` labels extracted from the spawn request.
    pub labels: BTreeMap<String, String>,
}

/// Split protocol `env` into child environment, sanitized manifest environment, and labels.
///
/// - `HEXOMUX_LABEL_<k>=<v>` entries are extracted into `labels` and stripped from env.
/// - `HEXOMUX_EPHEMERAL_ENV=A,B` (or `*`) marks listed keys as child-only (excluded from manifest)
///   and is itself stripped from both child and manifest env.
/// - Daemon self-identity keys (`HEXOMUX_TERMINAL_ID`, `HEXOMUX_INCARNATION`, `HEXOMUX_SOCKET`)
///   are stripped from caller env (daemon always injects authoritative values on spawn).
/// - Secret keys matching [`is_secret_env_key`] and entries matching `extra_exclude_patterns`
///   (exact name or trailing `*` prefix pattern) are delivered to the child PTY but excluded from
///   `persisted_env`.
pub fn split_spawn_env(
    env: Vec<(String, String)>,
    extra_exclude_patterns: &[String],
) -> SplitSpawnEnv {
    let (without_labels, labels) = split_labels_from_env(env);
    let mut ephemeral_all = false;
    let mut ephemeral_keys: Vec<String> = Vec::new();
    let mut child_env = Vec::with_capacity(without_labels.len());

    for (k, v) in without_labels {
        if k == EPHEMERAL_ENV_KEY {
            for item in v.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                if item == "*" {
                    ephemeral_all = true;
                } else {
                    ephemeral_keys.push(item.to_string());
                }
            }
            continue;
        }
        if is_self_identity_env_key(&k) {
            continue;
        }
        child_env.push((k, v));
    }

    let persisted_env = if ephemeral_all {
        Vec::new()
    } else {
        filter_env_for_manifest(&child_env, &ephemeral_keys, extra_exclude_patterns)
    };

    SplitSpawnEnv {
        child_env,
        persisted_env,
        labels,
    }
}

/// Filter `env` pairs down to entries safe to persist in `manifest.json`.
pub fn filter_env_for_manifest(
    env: &[(String, String)],
    ephemeral_keys: &[String],
    extra_exclude_patterns: &[String],
) -> Vec<(String, String)> {
    env.iter()
        .filter(|(k, _)| {
            if is_self_identity_env_key(k) || is_secret_env_key(k) {
                return false;
            }
            if ephemeral_keys.iter().any(|ek| ek == k) {
                return false;
            }
            if extra_exclude_patterns
                .iter()
                .any(|pat| matches_env_pattern(k, pat))
            {
                return false;
            }
            true
        })
        .cloned()
        .collect()
}

fn matches_env_pattern(key: &str, pattern: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix('*') {
        return key.starts_with(prefix);
    }
    key == pattern
}
