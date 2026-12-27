use hexomux_proto::{MAX_ARG_STR_LEN, MAX_COMM_LEN};

/// Parse a raw OSC 7 / OSC 9;9 / OSC 1337 working-directory report into a local filesystem path.
///
/// Accepts `file://[host]/path` URIs (percent-decoding `%XX` escapes) as well as raw absolute
/// paths (`/path`). Returns `None` for empty or malformed values.
pub fn parse_osc7_cwd(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('\0');
    if trimmed.is_empty() {
        return None;
    }

    let path = if let Some(rest) = trimmed.strip_prefix("file://") {
        // Format: `file://[hostname]/abs/path` (hostname may be empty as in `file:///abs/path`)
        let slash_idx = rest.find('/')?;
        percent_decode(&rest[slash_idx..])?
    } else if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        return None;
    };

    if path.is_empty() || path.contains('\0') {
        return None;
    }
    Some(truncate_utf8(&path, MAX_ARG_STR_LEN))
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = hex_val(bytes[i + 1])?;
            let lo = hex_val(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

/// Resolve the foreground process group leader PID currently owning `shell_pid`'s controlling PTY
/// without duplicating any PTY file descriptors.
pub fn lookup_foreground_pid(shell_pid: u32) -> Option<u32> {
    #[cfg(target_os = "linux")]
    if let Some(tpgid) = linux_proc_tpgid(shell_pid) {
        return Some(tpgid);
    }

    #[cfg(target_os = "macos")]
    if let Some(tpgid) = macos_proc_tpgid(shell_pid) {
        return Some(tpgid);
    }

    Some(shell_pid)
}

#[cfg(target_os = "linux")]
fn linux_proc_tpgid(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rparen = stat.rfind(')')?;
    let fields: Vec<&str> = stat.get(rparen + 2..)?.split_whitespace().collect();
    // Fields after `(comm)`: 0=state, 1=ppid, 2=pgrp, 3=session, 4=tty_nr, 5=tpgid
    let tpgid: i32 = fields.get(5)?.parse().ok()?;
    if tpgid > 0 {
        Some(tpgid as u32)
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
fn macos_proc_tpgid(pid: u32) -> Option<u32> {
    let out = std::process::Command::new("ps")
        .args(["-o", "tpgid=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let tpgid: i32 = std::str::from_utf8(&out.stdout).ok()?.trim().parse().ok()?;
    if tpgid > 0 {
        Some(tpgid as u32)
    } else {
        None
    }
}

/// Look up the current working directory of OS process `pid` via `/proc/<pid>/cwd` (Linux) or
/// `lsof` fallback (macOS), using zero `unsafe` code.
pub fn lookup_proc_cwd(pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let path = std::fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
        let s = path.to_str()?;
        if s.is_empty() {
            return None;
        }
        Some(truncate_utf8(s, MAX_ARG_STR_LEN))
    }

    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("lsof")
            .args(["-a", "-p", &pid.to_string(), "-d", "cwd", "-Fn"])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = std::str::from_utf8(&out.stdout).ok()?;
        for line in text.lines() {
            if let Some(path) = line.strip_prefix('n') {
                if !path.is_empty() {
                    return Some(truncate_utf8(path, MAX_ARG_STR_LEN));
                }
            }
        }
        None
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

/// Look up the short process name (`comm`) of OS process `pid` via `/proc/<pid>/comm` (Linux) or
/// `ps -o comm= -p <pid>` (macOS), using zero `unsafe` code.
pub fn lookup_proc_comm(pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let raw = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        Some(truncate_utf8(trimmed, MAX_COMM_LEN))
    }

    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("ps")
            .args(["-o", "comm=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = std::str::from_utf8(&out.stdout).ok()?.trim();
        if text.is_empty() {
            return None;
        }
        let base = std::path::Path::new(text)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(text);
        Some(truncate_utf8(base, MAX_COMM_LEN))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}
