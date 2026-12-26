use std::path::PathBuf;
use std::time::{Duration, Instant};

use hexomux_proto::Message;
#[cfg(feature = "gpu")]
use hexomux_viewer::{compare_pixel_buffers, GpuBackendConfig, GpuRenderer};
use hexomux_viewer::{
    list_fixture_files, load_fixture_file, render_viewer_frame_with_max_tiles, run_desktop_viewer,
    LiveClient, LiveClientConfig, PixelBuffer, RenderOptions, Theme, WindowConfig,
    MAX_TILES_PER_PAGE,
};

enum Source {
    Fixture(PathBuf),
    Socket(PathBuf),
}

enum FrameTarget {
    Default,
    Last,
    Index(usize),
}

fn print_usage() {
    eprintln!(
        "hexomux-viewer — standalone HexoMux Wire Protocol v1 visual test viewer\n\
         \n\
         USAGE:\n\
         \thexomux-viewer --fixture <FILE_OR_DIR> [OPTIONS]\n\
         \thexomux-viewer --socket <UNIX_SOCK>    [OPTIONS]\n\
         \n\
         MODES:\n\
         \t--fixture <PATH>         Offline replay of a .hmx v1 fixture file (or directory in --headless)\n\
         \t--socket <PATH>          Connect live to a hexomux / hexomux-mock Unix domain socket\n\
         \t--headless               Render without opening a desktop window (for CI & screenshots)\n\
         \n\
         HEADLESS OUTPUT:\n\
         \t--out <FILE.png>         Output PNG screenshot path (single fixture or live capture)\n\
         \t--out-dir <DIR>          Output directory for batch fixture screenshots\n\
         \t--frame <N|last>         Replay frame index (0-based) or 'last' (default: last in headless)\n\
         \t--frames <N>             Live headless mode: wait for >= N grid frames (default: 8)\n\
         \t--timeout-secs <N>       Live headless mode timeout in seconds (default: 10)\n\
         \n\
         VIEWER & INSPECTOR OPTIONS:\n\
         \t--width <PX>             Window / framebuffer width (default: 1180)\n\
         \t--height <PX>            Window / framebuffer height (default: 720)\n\
         \t--scale <1..3>           Integer cell pixel scale (default: 1)\n\
         \t--fps <N>                Replay playback speed in FPS (default: 4)\n\
         \t--subscribe-limit <N>    Max terminals to subscribe to in live mode (default: 256, 0=all)\n\
         \t--dirty-overlay          Enable dirty-row highlight overlay\n\
         \t--width-overlay          Enable wide CJK / spacer / grapheme / wrap overlay\n\
         \t--no-inspector           Hide the right-hand inspector metadata panel\n\
         \t--no-sync-gate           Bypass DEC mode 2026 synchronized-output redraw hold\n\
         \t--single                 Start in single focused terminal view\n\
         \t--multi                  Start in multi-terminal tiled view (default)\n\
         \t--max-tiles <N>          Max simultaneous tiles per page in multi-view (default: 16)\n\
         \t--gpu                    Enable optional wgpu shared-atlas GPU backend (build with --features gpu)\n\
         \t--no-dirty-batch         Disable GPU dirty-row batching (force full GPU redraw per frame)\n\
         \t--visual-diff            In --headless --gpu mode, verify pixel diff vs HV1 software reference\n\
         \t-h, --help               Print this help message"
    );
}

fn main() {
    let mut source: Option<Source> = None;
    let mut headless = false;
    let mut out_file: Option<PathBuf> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut frame_target = FrameTarget::Default;
    let mut live_target_frames: usize = 8;
    let mut timeout_secs: u64 = 10;
    let mut width: u32 = 1180;
    let mut height: u32 = 720;
    let mut replay_fps: u16 = 4;
    let mut subscribe_limit: usize = 256;
    let mut max_tiles: usize = MAX_TILES_PER_PAGE;
    let mut use_gpu = false;
    let mut gpu_dirty_batching = true;
    let mut visual_diff = false;
    let mut opts = RenderOptions::default();

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print_usage();
                return;
            }
            "--fixture" => {
                let v = next_val(&mut args, "--fixture");
                source = Some(Source::Fixture(PathBuf::from(v)));
            }
            "--socket" => {
                let v = next_val(&mut args, "--socket");
                source = Some(Source::Socket(PathBuf::from(v)));
            }
            "--headless" => headless = true,
            "--out" => out_file = Some(PathBuf::from(next_val(&mut args, "--out"))),
            "--out-dir" => out_dir = Some(PathBuf::from(next_val(&mut args, "--out-dir"))),
            "--frame" => {
                let v = next_val(&mut args, "--frame");
                frame_target = if v.eq_ignore_ascii_case("last") {
                    FrameTarget::Last
                } else {
                    let idx = parse_arg(&v, "--frame");
                    FrameTarget::Index(idx)
                };
            }
            "--frames" => {
                live_target_frames = parse_arg(&next_val(&mut args, "--frames"), "--frames")
            }
            "--timeout-secs" => {
                timeout_secs = parse_arg(&next_val(&mut args, "--timeout-secs"), "--timeout-secs");
            }
            "--width" => width = parse_arg(&next_val(&mut args, "--width"), "--width"),
            "--height" => height = parse_arg(&next_val(&mut args, "--height"), "--height"),
            "--scale" => {
                let sc: u32 = parse_arg(&next_val(&mut args, "--scale"), "--scale");
                opts.scale = sc.clamp(1, 3);
            }
            "--fps" => replay_fps = parse_arg(&next_val(&mut args, "--fps"), "--fps"),
            "--subscribe-limit" => {
                subscribe_limit = parse_arg(
                    &next_val(&mut args, "--subscribe-limit"),
                    "--subscribe-limit",
                );
            }
            "--dirty-overlay" => opts.show_dirty_rows = true,
            "--width-overlay" => opts.show_width_overlay = true,
            "--no-inspector" => opts.show_inspector = false,
            "--no-sync-gate" => opts.respect_sync_output = false,
            "--single" => opts.multi_view = false,
            "--multi" => opts.multi_view = true,
            "--max-tiles" => {
                max_tiles = parse_arg(&next_val(&mut args, "--max-tiles"), "--max-tiles");
            }
            "--gpu" => use_gpu = true,
            "--no-dirty-batch" => gpu_dirty_batching = false,
            "--visual-diff" => visual_diff = true,
            other => {
                eprintln!("unknown argument: {other}");
                print_usage();
                std::process::exit(2);
            }
        }
    }

    let Some(source) = source else {
        eprintln!("error: specify either --fixture <PATH> or --socket <PATH>");
        print_usage();
        std::process::exit(2);
    };

    if let Err(err) = run(
        source,
        headless,
        out_file,
        out_dir,
        frame_target,
        live_target_frames,
        timeout_secs,
        width,
        height,
        replay_fps,
        subscribe_limit,
        max_tiles,
        use_gpu,
        gpu_dirty_batching,
        visual_diff,
        opts,
    ) {
        eprintln!("hexomux-viewer error: {err}");
        std::process::exit(1);
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    source: Source,
    headless: bool,
    out_file: Option<PathBuf>,
    out_dir: Option<PathBuf>,
    frame_target: FrameTarget,
    live_target_frames: usize,
    timeout_secs: u64,
    width: u32,
    height: u32,
    replay_fps: u16,
    subscribe_limit: usize,
    max_tiles: usize,
    use_gpu: bool,
    gpu_dirty_batching: bool,
    visual_diff: bool,
    opts: RenderOptions,
) -> Result<(), String> {
    #[cfg(not(feature = "gpu"))]
    if use_gpu || visual_diff {
        return Err(
            "GPU backend not compiled in; rebuild with `cargo run -p hexomux-viewer --features gpu ...`"
                .into(),
        );
    }

    let theme = Theme::default();

    #[cfg(feature = "gpu")]
    let mut gpu_renderer = if headless && use_gpu {
        let r = GpuRenderer::new(GpuBackendConfig {
            width: width.max(1),
            height: height.max(1),
            dirty_batching: gpu_dirty_batching,
            ..GpuBackendConfig::default()
        })?;
        eprintln!(
            "[gpu] adapter='{}' backend={} type={} atlas={}x{} dirty_batch={}",
            r.adapter_info().name,
            r.adapter_info().backend,
            r.adapter_info().device_type,
            GpuBackendConfig::default().atlas_width,
            GpuBackendConfig::default().atlas_height,
            gpu_dirty_batching,
        );
        Some(r)
    } else {
        None
    };

    let render_headless = |state: &hexomux_viewer::ViewerState,
                           fb: &mut PixelBuffer,
                           #[cfg(feature = "gpu")] gpu: &mut Option<GpuRenderer>|
     -> Result<String, String> {
        #[cfg(feature = "gpu")]
        if let Some(ref mut gr) = gpu {
            let (_hit, stats) = gr.render_viewer_frame(state, &opts, &theme, max_tiles)?;
            let gpu_fb = gr.readback_to_pixel_buffer()?;
            let mut note = format!(
                "gpu={:.2}ms inst={} dirty={}/{} atlas={}",
                stats.total_frame_us as f64 / 1000.0,
                stats.instances_drawn,
                stats.dirty_rows_drawn,
                stats.total_visible_rows,
                stats.atlas_glyph_count
            );
            if visual_diff {
                render_viewer_frame_with_max_tiles(state, &opts, &theme, max_tiles, fb);
                let diff = compare_pixel_buffers(fb, &gpu_fb);
                note.push_str(&format!(
                    " diff={}/{} (max_d={})",
                    diff.differing_pixels, diff.total_pixels, diff.max_channel_delta
                ));
            }
            *fb = gpu_fb;
            return Ok(note);
        }
        render_viewer_frame_with_max_tiles(state, &opts, &theme, max_tiles, fb);
        Ok("sw".into())
    };

    match source {
        Source::Fixture(path) => {
            if path.is_dir() {
                if !headless {
                    return Err(
                        "directory path for --fixture is supported with --headless (pass a single .hmx file for interactive window)".into(),
                    );
                }
                let files = list_fixture_files(&path)?;
                if files.is_empty() {
                    return Err(format!("no .hmx fixtures found in {}", path.display()));
                }
                let mut fb = PixelBuffer::new(width.max(1), height.max(1), theme.canvas_bg);
                for file in &files {
                    let mut state = load_fixture_file(file)?;
                    apply_frame_target(&mut state, &frame_target, true);
                    #[cfg(feature = "gpu")]
                    let note = render_headless(&state, &mut fb, &mut gpu_renderer)?;
                    #[cfg(not(feature = "gpu"))]
                    let note = render_headless(&state, &mut fb)?;
                    if let Some(ref dir) = out_dir {
                        let stem = file
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("fixture");
                        let png_path = dir.join(format!("{stem}.png"));
                        fb.save_png(&png_path)?;
                        println!(
                            "rendered {} -> {} ({}x{}, frame {}/{}, {})",
                            file.display(),
                            png_path.display(),
                            fb.width(),
                            fb.height(),
                            state.cursor_index + 1,
                            state.timeline.len(),
                            note
                        );
                    } else {
                        let png = fb.encode_png()?;
                        println!(
                            "verified {} ({}x{}, png={}B, frame {}/{}, terminals={}, {})",
                            file.display(),
                            fb.width(),
                            fb.height(),
                            png.len(),
                            state.cursor_index + 1,
                            state.timeline.len(),
                            state.terminal_count(),
                            note
                        );
                    }
                }
                return Ok(());
            }

            let mut state = load_fixture_file(&path)?;
            apply_frame_target(&mut state, &frame_target, headless);

            if headless {
                let mut fb = PixelBuffer::new(width.max(1), height.max(1), theme.canvas_bg);
                #[cfg(feature = "gpu")]
                let note = render_headless(&state, &mut fb, &mut gpu_renderer)?;
                #[cfg(not(feature = "gpu"))]
                let note = render_headless(&state, &mut fb)?;
                if let Some(out) = out_file {
                    fb.save_png(&out)?;
                    println!(
                        "saved {} ({}x{}, frame {}/{}, terminals={}, {})",
                        out.display(),
                        fb.width(),
                        fb.height(),
                        state.cursor_index + 1,
                        state.timeline.len(),
                        state.terminal_count(),
                        note
                    );
                } else {
                    let png = fb.encode_png()?;
                    println!(
                        "rendered {} ({}x{}, png={}B, frame {}/{}, terminals={}, {})",
                        path.display(),
                        fb.width(),
                        fb.height(),
                        png.len(),
                        state.cursor_index + 1,
                        state.timeline.len(),
                        state.terminal_count(),
                        note
                    );
                }
                Ok(())
            } else {
                let win_cfg = WindowConfig {
                    title: format!(
                        "HexoMux Viewer ({}) — Replay: {}",
                        if use_gpu { "GPU wgpu" } else { "SW" },
                        path.display()
                    ),
                    width,
                    height,
                    replay_fps,
                    options: opts,
                    screenshot_dir: PathBuf::from("."),
                    use_gpu,
                    gpu_dirty_batching,
                    max_tiles_per_page: max_tiles,
                };
                run_desktop_viewer(state, None, win_cfg)
            }
        }
        Source::Socket(sock) => {
            let mut live_cfg = LiveClientConfig::new(&sock);
            live_cfg.subscribe_limit = subscribe_limit;
            let (mut client, mut state) = LiveClient::connect(&live_cfg)?;

            if headless {
                let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
                let mut grid_frames = 0usize;
                while grid_frames < live_target_frames.max(1) {
                    if Instant::now() >= deadline {
                        return Err(format!(
                            "timed out after {timeout_secs}s waiting for {live_target_frames} live grid frames (got {grid_frames}, terminals={})",
                            state.terminal_count()
                        ));
                    }
                    let before = state.timeline.len();
                    client.wait_into(&mut state, true, Duration::from_millis(50));
                    for entry in &state.timeline[before..] {
                        if matches!(
                            entry.message,
                            Message::GridSnapshot { .. } | Message::GridUpdate { .. }
                        ) {
                            grid_frames += 1;
                        }
                    }
                }
                let mut fb = PixelBuffer::new(width.max(1), height.max(1), theme.canvas_bg);
                #[cfg(feature = "gpu")]
                let note = render_headless(&state, &mut fb, &mut gpu_renderer)?;
                #[cfg(not(feature = "gpu"))]
                let note = render_headless(&state, &mut fb)?;
                if let Some(out) = out_file {
                    fb.save_png(&out)?;
                    println!(
                        "live captured {} -> {} ({}x{}, grid_frames={}, terminals={}, {})",
                        sock.display(),
                        out.display(),
                        fb.width(),
                        fb.height(),
                        grid_frames,
                        state.terminal_count(),
                        note
                    );
                } else {
                    let png = fb.encode_png()?;
                    println!(
                        "live verified {} ({}x{}, png={}B, grid_frames={}, terminals={}, {})",
                        sock.display(),
                        fb.width(),
                        fb.height(),
                        png.len(),
                        grid_frames,
                        state.terminal_count(),
                        note
                    );
                }
                Ok(())
            } else {
                let win_cfg = WindowConfig {
                    title: format!(
                        "HexoMux Viewer ({}) — Live: {}",
                        if use_gpu { "GPU wgpu" } else { "SW" },
                        sock.display()
                    ),
                    width,
                    height,
                    replay_fps,
                    options: opts,
                    screenshot_dir: PathBuf::from("."),
                    use_gpu,
                    gpu_dirty_batching,
                    max_tiles_per_page: max_tiles,
                };
                run_desktop_viewer(state, Some(client), win_cfg)
            }
        }
    }
}

fn apply_frame_target(
    state: &mut hexomux_viewer::ViewerState,
    target: &FrameTarget,
    headless: bool,
) {
    match *target {
        FrameTarget::Default if headless => state.seek_last(),
        FrameTarget::Default => {}
        FrameTarget::Last => state.seek_last(),
        FrameTarget::Index(i) => state.seek_to(i),
    }
}

fn next_val(args: &mut impl Iterator<Item = String>, flag: &str) -> String {
    match args.next() {
        Some(v) => v,
        None => {
            eprintln!("missing value for {flag}");
            std::process::exit(2);
        }
    }
}

fn parse_arg<T: std::str::FromStr>(val: &str, flag: &str) -> T {
    match val.parse() {
        Ok(v) => v,
        Err(_) => {
            eprintln!("invalid value for {flag}: {val}");
            std::process::exit(2);
        }
    }
}
