//! Optional `wgpu` GPU rendering backend with a shared glyph atlas, retained compositing target,
//! batched dirty-row draws, visual parity diffing, and GPU context-loss recovery.
//!
//! Enabled via Cargo feature `gpu` (`cargo build -p hexomux-viewer --features gpu`).
//! Strictly preserves `unsafe_code = "forbid"` and zero HexoKit / browser dependencies.

pub mod atlas;
pub mod renderer;

pub use atlas::{AtlasKey, AtlasRegion, GlyphAtlas};
pub use renderer::{
    compare_pixel_buffers, GpuAdapterInfo, GpuBackendConfig, GpuFrameStats, GpuMemoryUsage,
    GpuRenderer, VisualDiffReport,
};
