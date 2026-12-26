use std::collections::HashMap;
use std::path::{Path, PathBuf};

use hexomux_proto::{
    FragmentHeader, FragmentReassembler, Frame, Message, DEFAULT_MAX_FRAME_PAYLOAD_LEN,
};

use crate::state::{TimelineEntry, ViewerState};

/// Default synthetic timestamp spacing (in milliseconds) between replayed logical messages.
pub const DEFAULT_REPLAY_STEP_MS: u64 = 100;

/// Decode a raw Wire Protocol v1 `.hmx` byte stream into deterministic [`TimelineEntry`] records.
pub fn decode_fixture_bytes(bytes: &[u8], step_ms: u64) -> Result<Vec<TimelineEntry>, String> {
    let mut offset = 0usize;
    let mut reassembler = FragmentReassembler::new();
    let mut stream_frame_counts: HashMap<u32, usize> = HashMap::new();
    let mut entries = Vec::new();

    while offset < bytes.len() {
        let (frame, consumed) =
            Frame::decode_from_slice(&bytes[offset..], DEFAULT_MAX_FRAME_PAYLOAD_LEN)
                .map_err(|e| format!("frame decode error at byte {offset}: {e}"))?;
        offset += consumed;

        let is_frag = frame.header.flags.is_fragmented();
        let frag_stream_id = if is_frag {
            let hdr = FragmentHeader::decode(&frame.payload)
                .map_err(|e| format!("fragment header decode error at byte {offset}: {e}"))?;
            let count = stream_frame_counts.entry(hdr.stream_id).or_insert(0);
            *count += 1;
            Some(hdr.stream_id)
        } else {
            None
        };

        if let Some(reassembled) = reassembler
            .push(frame)
            .map_err(|e| format!("fragment reassembly error at byte {offset}: {e}"))?
        {
            let (_req_id, message) = Message::from_reassembled(&reassembled)
                .map_err(|e| format!("message decode error at byte {offset}: {e}"))?;
            let (wire_frames, was_fragmented) = if let Some(sid) = frag_stream_id {
                let count = stream_frame_counts.remove(&sid).unwrap_or(1);
                (count, true)
            } else {
                (1, false)
            };
            let idx = entries.len();
            let ts = (idx as u64).saturating_mul(step_ms);
            entries.push(TimelineEntry::build(
                idx,
                ts,
                wire_frames,
                was_fragmented,
                message,
            ));
        }
    }

    if reassembler.inflight_count() != 0 {
        return Err(format!(
            "fixture stream ended with {} incomplete fragmented message(s)",
            reassembler.inflight_count()
        ));
    }

    Ok(entries)
}

/// Load a single `.hmx` fixture file into a [`ViewerState`] in Replay mode.
pub fn load_fixture_file(path: &Path) -> Result<ViewerState, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("read fixture {}: {e}", path.display()))?;
    let entries = decode_fixture_bytes(&bytes, DEFAULT_REPLAY_STEP_MS)?;
    let label = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| path.display().to_string());
    Ok(ViewerState::new_replay(label, entries))
}

/// Discover all `.hmx` fixture files inside `dir`, sorted deterministically by filename.
pub fn list_fixture_files(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut paths = Vec::new();
    let rd = std::fs::read_dir(dir).map_err(|e| format!("read_dir {}: {e}", dir.display()))?;
    for entry in rd {
        let entry = entry.map_err(|e| format!("dir entry error: {e}"))?;
        let path = entry.path();
        if path.is_file() && path.extension().and_then(|s| s.to_str()) == Some("hmx") {
            paths.push(path);
        }
    }
    paths.sort();
    Ok(paths)
}
