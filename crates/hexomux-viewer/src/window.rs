use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hexomux_proto::{KeyCode, KeyEventKind, Modifiers, SubscriptionPriority};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{Window, WindowAttributes, WindowId};

use crate::canvas::PixelBuffer;
#[cfg(feature = "gpu")]
use crate::gpu::{GpuBackendConfig, GpuRenderer};
use crate::live::LiveClient;
use crate::palette::Theme;
use crate::renderer::{
    render_viewer_frame_with_max_tiles, LayoutHitMap, RenderOptions, ToolbarAction,
    MAX_TILES_PER_PAGE,
};
use crate::state::ViewerState;

/// Configuration for launching the interactive standalone desktop window.
#[derive(Debug, Clone)]
pub struct WindowConfig {
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub replay_fps: u16,
    pub options: RenderOptions,
    pub screenshot_dir: PathBuf,
    /// Use the optional `wgpu` GPU rendering backend (requires Cargo feature `gpu`).
    pub use_gpu: bool,
    /// Enable dirty-row batching when `use_gpu` is enabled (default: `true`).
    pub gpu_dirty_batching: bool,
    /// Maximum simultaneous tiles per page in multi-terminal view (default: 16).
    pub max_tiles_per_page: usize,
}

impl Default for WindowConfig {
    fn default() -> Self {
        Self {
            title: "HexoMux Visual Viewer (Wire Protocol v1)".into(),
            width: 1180,
            height: 720,
            replay_fps: 4,
            options: RenderOptions::default(),
            screenshot_dir: PathBuf::from("."),
            use_gpu: false,
            gpu_dirty_batching: true,
            max_tiles_per_page: MAX_TILES_PER_PAGE,
        }
    }
}

/// Launch the standalone cross-platform desktop window (Linux X11/Wayland, macOS AppKit).
pub fn run_desktop_viewer(
    state: ViewerState,
    live: Option<LiveClient>,
    config: WindowConfig,
) -> Result<(), String> {
    let event_loop = EventLoop::new().map_err(|e| format!("create event loop: {e}"))?;
    let mut app = ViewerApp::new(state, live, config);
    event_loop
        .run_app(&mut app)
        .map_err(|e| format!("run event loop: {e}"))
}

#[cfg(feature = "gpu")]
struct GpuPresenter {
    renderer: GpuRenderer,
    surface: wgpu::Surface<'static>,
    surface_cfg: wgpu::SurfaceConfiguration,
}

struct ViewerApp {
    state: ViewerState,
    live: Option<LiveClient>,
    opts: RenderOptions,
    theme: Theme,
    config: WindowConfig,
    window: Option<Arc<Window>>,
    _context: Option<softbuffer::Context<Arc<Window>>>,
    surface: Option<softbuffer::Surface<Arc<Window>, Arc<Window>>>,
    #[cfg(feature = "gpu")]
    gpu: Option<GpuPresenter>,
    framebuffer: PixelBuffer,
    hit_map: LayoutHitMap,
    modifiers: ModifiersState,
    mouse_pos: (i32, i32),
    pinned_cell: Option<(u16, u16)>,
    last_replay_step: Instant,
    last_blink_toggle: Instant,
    screenshot_counter: u32,
    dirty_render: bool,
}

impl ViewerApp {
    fn new(state: ViewerState, live: Option<LiveClient>, config: WindowConfig) -> Self {
        let mut opts = config.options.clone();
        if state.is_live() {
            opts.playing = true;
        }
        let theme = Theme::default();
        let fb = PixelBuffer::new(config.width.max(1), config.height.max(1), theme.canvas_bg);
        Self {
            state,
            live,
            opts,
            theme,
            config,
            window: None,
            _context: None,
            surface: None,
            #[cfg(feature = "gpu")]
            gpu: None,
            framebuffer: fb,
            hit_map: LayoutHitMap::default(),
            modifiers: ModifiersState::empty(),
            mouse_pos: (0, 0),
            pinned_cell: None,
            last_replay_step: Instant::now(),
            last_blink_toggle: Instant::now(),
            screenshot_counter: 0,
            dirty_render: true,
        }
    }

    fn apply_toolbar_action(&mut self, action: ToolbarAction) {
        match action {
            ToolbarAction::TogglePlay => {
                self.opts.playing = !self.opts.playing;
                if self.state.is_live() && self.opts.playing {
                    self.state.seek_last();
                }
                self.last_replay_step = Instant::now();
            }
            ToolbarAction::StepBack => {
                self.opts.playing = false;
                self.state.step_backward();
            }
            ToolbarAction::StepForward => {
                self.opts.playing = false;
                self.state.step_forward();
            }
            ToolbarAction::ToggleDirty => {
                self.opts.show_dirty_rows = !self.opts.show_dirty_rows;
            }
            ToolbarAction::ToggleWidths => {
                self.opts.show_width_overlay = !self.opts.show_width_overlay;
            }
            ToolbarAction::ToggleSyncGate => {
                self.opts.respect_sync_output = !self.opts.respect_sync_output;
            }
            ToolbarAction::ToggleMultiView => {
                self.opts.multi_view = !self.opts.multi_view;
            }
            ToolbarAction::ToggleInspector => {
                self.opts.show_inspector = !self.opts.show_inspector;
            }
        }
        self.dirty_render = true;
    }

    fn update_focus_priority(&mut self) {
        let Some(ref live) = self.live else {
            return;
        };
        let Some(focused) = self.state.focused_terminal else {
            return;
        };
        let _ = live.send_set_priority(focused.terminal_id, SubscriptionPriority::High, 0);
    }

    fn save_screenshot(&mut self) {
        self.screenshot_counter += 1;
        let path = self.config.screenshot_dir.join(format!(
            "hexomux-viewer-shot-{}.png",
            self.screenshot_counter
        ));
        #[cfg(feature = "gpu")]
        if let Some(ref gpu) = self.gpu {
            match gpu
                .renderer
                .readback_to_pixel_buffer()
                .and_then(|pb| pb.save_png(&path))
            {
                Ok(()) => {
                    self.state.status_notice = Some(format!("Saved GPU {}", path.display()));
                }
                Err(err) => {
                    self.state.status_notice = Some(format!("GPU PNG error: {err}"));
                }
            }
            self.dirty_render = true;
            return;
        }
        match self.framebuffer.save_png(&path) {
            Ok(()) => {
                self.state.status_notice = Some(format!("Saved {}", path.display()));
            }
            Err(err) => {
                self.state.status_notice = Some(format!("PNG error: {err}"));
            }
        }
        self.dirty_render = true;
    }

    fn handle_key(&mut self, key: &Key, event_loop: &ActiveEventLoop) {
        // Live interactive keyboard forwarding mode
        if self.opts.input_mode {
            if matches!(key, Key::Named(NamedKey::Escape)) {
                self.opts.input_mode = false;
                self.state.status_notice = Some("Exited live input mode".into());
                self.dirty_render = true;
                return;
            }
            if let (Some(ref live), Some(tref)) = (&self.live, self.state.focused_terminal) {
                let mods = map_modifiers(self.modifiers);
                match key {
                    Key::Character(s) if mods.0 == 0 => {
                        let _ = live.send_input_text(tref, s.as_str());
                    }
                    Key::Character(s) => {
                        if let Some(ch) = s.chars().next() {
                            let _ = live.send_input_key(
                                tref,
                                KeyCode::Char(ch),
                                mods,
                                KeyEventKind::Press,
                            );
                        }
                    }
                    Key::Named(named) => {
                        if let Some(kc) = map_named_key(*named) {
                            let _ = live.send_input_key(tref, kc, mods, KeyEventKind::Press);
                        }
                    }
                    _ => {}
                }
            }
            return;
        }

        match key {
            Key::Named(NamedKey::Escape) => event_loop.exit(),
            Key::Named(NamedKey::Space) => self.apply_toolbar_action(ToolbarAction::TogglePlay),
            Key::Named(NamedKey::ArrowRight) => {
                self.apply_toolbar_action(ToolbarAction::StepForward);
            }
            Key::Named(NamedKey::ArrowLeft) => {
                self.apply_toolbar_action(ToolbarAction::StepBack);
            }
            Key::Named(NamedKey::Home) => {
                self.opts.playing = false;
                self.state.seek_first();
                self.dirty_render = true;
            }
            Key::Named(NamedKey::End) => {
                self.state.seek_last();
                self.dirty_render = true;
            }
            Key::Named(NamedKey::Tab) => {
                self.state.cycle_focus(self.modifiers.shift_key());
                self.pinned_cell = None;
                self.opts.inspected_cell = None;
                self.update_focus_priority();
                self.dirty_render = true;
            }
            Key::Named(NamedKey::PageDown) => {
                let pages = self
                    .state
                    .terminal_count()
                    .div_ceil(MAX_TILES_PER_PAGE)
                    .max(1);
                self.opts.tile_page = (self.opts.tile_page + 1) % pages;
                self.dirty_render = true;
            }
            Key::Named(NamedKey::PageUp) => {
                let pages = self
                    .state
                    .terminal_count()
                    .div_ceil(MAX_TILES_PER_PAGE)
                    .max(1);
                self.opts.tile_page = if self.opts.tile_page == 0 {
                    pages - 1
                } else {
                    self.opts.tile_page - 1
                };
                self.dirty_render = true;
            }
            Key::Character(c) => match c.as_str() {
                "q" | "Q" => event_loop.exit(),
                "." => self.apply_toolbar_action(ToolbarAction::StepForward),
                "," => self.apply_toolbar_action(ToolbarAction::StepBack),
                "d" | "D" => self.apply_toolbar_action(ToolbarAction::ToggleDirty),
                "w" | "W" => self.apply_toolbar_action(ToolbarAction::ToggleWidths),
                "s" | "S" => self.apply_toolbar_action(ToolbarAction::ToggleSyncGate),
                "i" | "I" => self.apply_toolbar_action(ToolbarAction::ToggleInspector),
                "m" | "M" => self.apply_toolbar_action(ToolbarAction::ToggleMultiView),
                "c" | "C" => {
                    self.opts.show_cursor = !self.opts.show_cursor;
                    self.dirty_render = true;
                }
                "[" => {
                    self.config.replay_fps = (self.config.replay_fps / 2).max(1);
                    self.state.status_notice =
                        Some(format!("Replay speed: {} fps", self.config.replay_fps));
                    self.dirty_render = true;
                }
                "]" => {
                    self.config.replay_fps =
                        (self.config.replay_fps.saturating_mul(2)).clamp(1, 60);
                    self.state.status_notice =
                        Some(format!("Replay speed: {} fps", self.config.replay_fps));
                    self.dirty_render = true;
                }
                "+" | "=" => {
                    self.opts.scale = (self.opts.scale + 1).min(3);
                    self.dirty_render = true;
                }
                "-" => {
                    self.opts.scale = self.opts.scale.saturating_sub(1).max(1);
                    self.dirty_render = true;
                }
                "p" | "P" => self.save_screenshot(),
                "t" | "T" if self.live.is_some() => {
                    self.opts.input_mode = true;
                    self.state.status_notice =
                        Some("Live INPUT mode (Esc to return to inspector)".into());
                    self.dirty_render = true;
                }
                "r" | "R" if self.live.is_some() => {
                    if let Some(ref mut live) = self.live {
                        match live.reconnect(&mut self.state) {
                            Ok(()) => {
                                self.state.status_notice =
                                    Some("Reconnected live UDS session".into());
                            }
                            Err(err) => {
                                self.state.status_notice = Some(format!("Reconnect failed: {err}"));
                            }
                        }
                        self.dirty_render = true;
                    }
                }
                "f" | "F" if self.live.is_some() => {
                    if let (Some(ref live), Some(buf)) = (&self.live, self.state.focused_buffer()) {
                        let (new_cols, new_rows) = if buf.live.cols == 80 && buf.live.rows == 24 {
                            (100, 30)
                        } else {
                            (80, 24)
                        };
                        let _ = live.send_resize(buf.terminal_ref, new_cols, new_rows);
                        self.state.status_notice =
                            Some(format!("Requested live RESIZE -> {new_cols}x{new_rows}"));
                        self.dirty_render = true;
                    }
                }
                #[cfg(feature = "gpu")]
                "g" | "G" if self.gpu.is_some() => {
                    if let Some(ref mut gpu) = self.gpu {
                        gpu.renderer.simulate_context_loss();
                        self.state.status_notice =
                            Some("Simulated GPU context loss — recovering...".into());
                        self.dirty_render = true;
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    fn handle_click(&mut self) {
        let (px, py) = self.mouse_pos;
        for &(rect, action) in &self.hit_map.buttons {
            if rect.contains(px, py) {
                self.apply_toolbar_action(action);
                return;
            }
        }
        let hit_tile = self
            .hit_map
            .tiles
            .iter()
            .copied()
            .find(|t| t.tile_rect.contains(px, py));
        if let Some(tile) = hit_tile {
            let changed_focus = self.state.focused_terminal != Some(tile.terminal_ref);
            self.state.select_terminal(tile.terminal_ref);
            if changed_focus {
                self.pinned_cell = None;
                self.update_focus_priority();
            }
            if let Some(cell) = tile.pixel_to_cell(px, py) {
                if self.pinned_cell == Some(cell) && !changed_focus {
                    self.pinned_cell = None;
                } else {
                    self.pinned_cell = Some(cell);
                }
                self.opts.inspected_cell = self.pinned_cell;
            }
            self.dirty_render = true;
        }
    }

    fn handle_hover(&mut self) {
        if self.pinned_cell.is_some() {
            return;
        }
        let (px, py) = self.mouse_pos;
        let focused = self.state.focused_buffer().map(|b| b.terminal_ref);
        let hovered = self.hit_map.tiles.iter().find_map(|tile| {
            if Some(tile.terminal_ref) == focused {
                tile.pixel_to_cell(px, py)
            } else {
                None
            }
        });
        if hovered != self.opts.inspected_cell {
            self.opts.inspected_cell = hovered;
            self.dirty_render = true;
        }
    }

    fn tick(&mut self) {
        if let Some(ref mut live) = self.live {
            let received = live.poll_into(&mut self.state, self.opts.playing);
            if received > 0 {
                self.dirty_render = true;
            }
        } else if self.opts.playing {
            let step_interval =
                Duration::from_millis((1000 / u64::from(self.config.replay_fps.max(1))).max(16));
            if self.last_replay_step.elapsed() >= step_interval {
                self.last_replay_step = Instant::now();
                if !self.state.step_forward() {
                    self.opts.playing = false;
                }
                self.dirty_render = true;
            }
        }

        if self.last_blink_toggle.elapsed() >= Duration::from_millis(530) {
            self.last_blink_toggle = Instant::now();
            self.opts.cursor_blink_on = !self.opts.cursor_blink_on;
            self.dirty_render = true;
        }
    }

    fn present(&mut self) {
        let Some(ref window) = self.window else {
            return;
        };
        let size = window.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }

        #[cfg(feature = "gpu")]
        if let Some(ref mut gpu) = self.gpu {
            if gpu.renderer.is_context_lost() {
                if let Ok((fresh_renderer, fresh_surface, fresh_cfg)) = GpuRenderer::new_for_window(
                    GpuBackendConfig {
                        width: size.width,
                        height: size.height,
                        dirty_batching: self.config.gpu_dirty_batching,
                        ..GpuBackendConfig::default()
                    },
                    Arc::clone(window),
                ) {
                    gpu.renderer = fresh_renderer;
                    gpu.surface = fresh_surface;
                    gpu.surface_cfg = fresh_cfg;
                    self.state.status_notice = Some("GPU context recovered".into());
                }
            }
            if gpu.surface_cfg.width != size.width || gpu.surface_cfg.height != size.height {
                gpu.surface_cfg.width = size.width;
                gpu.surface_cfg.height = size.height;
                gpu.renderer.resize(size.width, size.height);
                let _ = gpu.renderer.configure_surface(&gpu.surface, &gpu.surface_cfg);
            }
            if let Ok((hit, _stats)) = gpu.renderer.render_viewer_frame(
                &self.state,
                &self.opts,
                &self.theme,
                self.config.max_tiles_per_page,
            ) {
                self.hit_map = hit;
                match gpu
                    .renderer
                    .present_to_surface(&gpu.surface, gpu.surface_cfg.format)
                {
                    Ok(()) => {}
                    Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                        let _ = gpu.renderer.configure_surface(&gpu.surface, &gpu.surface_cfg);
                        gpu.renderer.invalidate();
                    }
                    Err(_) => {}
                }
            }
            self.dirty_render = false;
            return;
        }

        self.framebuffer
            .resize(size.width, size.height, self.theme.canvas_bg);
        self.hit_map = render_viewer_frame_with_max_tiles(
            &self.state,
            &self.opts,
            &self.theme,
            self.config.max_tiles_per_page,
            &mut self.framebuffer,
        );

        if let Some(ref mut surface) = self.surface {
            if let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
            {
                let _ = surface.resize(w, h);
                if let Ok(mut buffer) = surface.buffer_mut() {
                    let src = self.framebuffer.pixels();
                    if buffer.len() == src.len() {
                        buffer.copy_from_slice(src);
                    }
                    let _ = buffer.present();
                }
            }
        }
        self.dirty_render = false;
    }
}

impl ApplicationHandler for ViewerApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = WindowAttributes::default()
            .with_title(self.config.title.clone())
            .with_inner_size(LogicalSize::new(self.config.width, self.config.height));
        let Ok(win) = event_loop.create_window(attrs) else {
            event_loop.exit();
            return;
        };
        let win = Arc::new(win);

        #[cfg(feature = "gpu")]
        if self.config.use_gpu {
            let gpu_cfg = GpuBackendConfig {
                width: self.config.width.max(1),
                height: self.config.height.max(1),
                dirty_batching: self.config.gpu_dirty_batching,
                ..GpuBackendConfig::default()
            };
            match GpuRenderer::new_for_window(gpu_cfg, Arc::clone(&win)) {
                Ok((renderer, surface, surface_cfg)) => {
                    self.state.status_notice = Some(format!(
                        "GPU: {} ({})",
                        renderer.adapter_info().name,
                        renderer.adapter_info().backend
                    ));
                    self.gpu = Some(GpuPresenter {
                        renderer,
                        surface,
                        surface_cfg,
                    });
                }
                Err(err) => {
                    self.state.status_notice =
                        Some(format!("GPU init failed ({err}); using SW fallback"));
                }
            }
        }

        let need_softbuffer = {
            #[cfg(feature = "gpu")]
            {
                self.gpu.is_none()
            }
            #[cfg(not(feature = "gpu"))]
            {
                true
            }
        };
        if need_softbuffer {
            if let Ok(ctx) = softbuffer::Context::new(Arc::clone(&win)) {
                if let Ok(surface) = softbuffer::Surface::new(&ctx, Arc::clone(&win)) {
                    self.surface = Some(surface);
                }
                self._context = Some(ctx);
            }
        }
        win.request_redraw();
        self.window = Some(win);
        self.dirty_render = true;
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(_) => {
                self.dirty_render = true;
                if let Some(ref win) = self.window {
                    win.request_redraw();
                }
            }
            WindowEvent::ModifiersChanged(m) => {
                self.modifiers = m.state();
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                self.handle_key(&event.logical_key, event_loop);
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.mouse_pos = (position.x as i32, position.y as i32);
                self.handle_hover();
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } => {
                self.handle_click();
            }
            WindowEvent::RedrawRequested => {
                self.present();
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.tick();
        if self.dirty_render {
            if let Some(ref win) = self.window {
                win.request_redraw();
            }
        }
        let poll_interval = if self.live.is_some() {
            Duration::from_millis(16)
        } else if self.opts.playing {
            Duration::from_millis(25)
        } else {
            Duration::from_millis(100)
        };
        event_loop.set_control_flow(ControlFlow::WaitUntil(Instant::now() + poll_interval));
    }
}

fn map_modifiers(m: ModifiersState) -> Modifiers {
    let mut bits = 0u8;
    if m.shift_key() {
        bits |= Modifiers::SHIFT;
    }
    if m.alt_key() {
        bits |= Modifiers::ALT;
    }
    if m.control_key() {
        bits |= Modifiers::CTRL;
    }
    if m.super_key() {
        bits |= Modifiers::SUPER;
    }
    Modifiers(bits)
}

fn map_named_key(k: NamedKey) -> Option<KeyCode> {
    match k {
        NamedKey::Enter => Some(KeyCode::Enter),
        NamedKey::Tab => Some(KeyCode::Tab),
        NamedKey::Backspace => Some(KeyCode::Backspace),
        NamedKey::Escape => Some(KeyCode::Escape),
        NamedKey::ArrowUp => Some(KeyCode::Up),
        NamedKey::ArrowDown => Some(KeyCode::Down),
        NamedKey::ArrowLeft => Some(KeyCode::Left),
        NamedKey::ArrowRight => Some(KeyCode::Right),
        NamedKey::Home => Some(KeyCode::Home),
        NamedKey::End => Some(KeyCode::End),
        NamedKey::PageUp => Some(KeyCode::PageUp),
        NamedKey::PageDown => Some(KeyCode::PageDown),
        NamedKey::Insert => Some(KeyCode::Insert),
        NamedKey::Delete => Some(KeyCode::Delete),
        NamedKey::Space => Some(KeyCode::Char(' ')),
        NamedKey::F1 => Some(KeyCode::F(1)),
        NamedKey::F2 => Some(KeyCode::F(2)),
        NamedKey::F3 => Some(KeyCode::F(3)),
        NamedKey::F4 => Some(KeyCode::F(4)),
        NamedKey::F5 => Some(KeyCode::F(5)),
        NamedKey::F6 => Some(KeyCode::F(6)),
        NamedKey::F7 => Some(KeyCode::F(7)),
        NamedKey::F8 => Some(KeyCode::F(8)),
        NamedKey::F9 => Some(KeyCode::F(9)),
        NamedKey::F10 => Some(KeyCode::F(10)),
        NamedKey::F11 => Some(KeyCode::F(11)),
        NamedKey::F12 => Some(KeyCode::F(12)),
        _ => None,
    }
}
