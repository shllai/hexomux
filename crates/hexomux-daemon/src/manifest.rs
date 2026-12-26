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
