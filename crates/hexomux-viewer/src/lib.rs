//! Standalone software visual test viewer, Wire Protocol v1 fixture replayer,
//! and live Unix-socket terminal grid inspector for HexoMux.
//!
//! Zero HexoKit dependency, zero browser dependency, and `unsafe_code = "forbid"`.

pub mod canvas;
pub mod font;
#[cfg(feature = "gpu")]
pub mod gpu;
pub mod live;
pub mod palette;
pub mod renderer;
pub mod replay;
pub mod state;
pub mod window;

pub use canvas::{PixelBuffer, Rect};
#[cfg(feature = "gpu")]
pub use gpu::{
    compare_pixel_buffers, GpuAdapterInfo, GpuBackendConfig, GpuFrameStats, GpuMemoryUsage,
    GpuRenderer, VisualDiffReport,
};
pub use live::{LiveClient, LiveClientConfig, LiveEvent};
pub use palette::{indexed_color, resolve_color, Rgb, Theme};
pub use renderer::{
    compute_tile_grid_for, render_grid_presentation, render_terminal_grid, render_tiled_grids_only,
    render_viewer_frame, render_viewer_frame_with_max_tiles, LayoutHitMap, RenderOptions, TileHit,
    ToolbarAction, MAX_TILES_PER_PAGE,
};
pub use replay::{decode_fixture_bytes, list_fixture_files, load_fixture_file};
pub use state::{
    GridPresentation, HandshakeSummary, RecordedEvent, TerminalBuffer, TimelineEntry, ViewerMode,
    ViewerState,
};
pub use window::{run_desktop_viewer, WindowConfig};

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
