use std::collections::VecDeque;
use std::fs::File;
use std::io::Write;
use std::sync::Arc;

use winit::window::Window;

use crate::args::Args;
use crate::benchmark::BenchmarkState;
use crate::flip_tracker::FlipTracker;
use crate::gpu_tier::GpuTier;
use crate::gpu_timer::GpuTimer;
use crate::metrics::{
    FrameMetrics, PacingAnalyzer, write_csv_row, write_frame_log_row, write_json_row,
};
use crate::pll::{PllController, PllDiagnostics};
use crate::uniforms::{ShaderUniforms, UniformBinding};
use crate::wp_presentation::{PresentEvent, WP_FLAG_HW_CLOCK, WP_FLAG_VSYNC, WpPresentation};

/// Per-submit data held until the compositor reports when that frame was shown.
#[derive(Clone, Copy)]
struct SubmitInfo {
    cpu_frame_ms: f32,
    cpu_submit_ns: u64,
    gpu_time_ms: Option<f32>,
    micro: Option<crate::gpu_timer::MicroTimings>,
    flip_latency_ms: Option<f32>,
}

/// Full GPU rendering state for one window.
///
/// Owns the wgpu surface, device, queue, pipeline, uniform binding, and all
/// per-frame timing state. Created once in [`App::resumed`] and driven by
/// `winit`'s `RedrawRequested` event.
pub struct State<'a> {
    pub surface: wgpu::Surface<'a>,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub config: wgpu::SurfaceConfiguration,
    pub window: Arc<Window>,
    render_pipeline: wgpu::RenderPipeline,
    uniform_binding: UniformBinding,
    start_time: std::time::Instant,
    last_frame_time: std::time::Instant,
    /// WSI-domain timestamp from the previous frame's post-present sample.
    /// Used to compute inter-frame deltas in the presentation engine's own
    /// nanosecond clock, which `max_render_time` cannot shift.
    last_pres_ts: Option<u64>,
    metrics: FrameMetrics,
    /// Phase-locked pacing analyzer fed every frame before the 500ms tick gate,
    /// so every individual frame's drift and sync score are captured.
    pacing: PacingAnalyzer,
    csv_file: Option<File>,
    json_file: Option<File>,
    /// Per-frame NDJSON pacing log, `None` when `--frame-log` is not passed or
    /// when the backend returns invalid presentation timestamps.
    frame_log_file: Option<File>,
    args: Args,
    current_uniforms: ShaderUniforms,
    /// Per-frame decaying stutter intensity. Set to `1.0` when a frame is
    /// detected as dropped or jitter exceeds the configured threshold,
    /// decremented by `STUTTER_DECAY_RATE` each frame toward `0.0`.
    stutter_decay: f32,
    /// Exponential moving average of `vblank_mul` sampled each frame from
    /// `FramePacingRecord`.  Tracks sustained delivery pressure: `1.0` = perfect
    /// on-time delivery, `2.0` = every frame costs two vblanks.  The EMA
    /// smooths over isolated spikes so only regime-level badness triggers yellow.
    vblank_mul_ema: f32,
    /// Decaying compositor-pressure indicator.  Set to `1.0` when
    /// `vblank_mul_ema` exceeds the `PACING_EMA_THRESHOLD`, decays at
    /// `PACING_DECAY_RATE` per frame when delivery recovers.
    pacing_decay: f32,
    /// Active benchmark state machine, `None` when not in `--bench-secs` mode.
    pub benchmark: Option<BenchmarkState>,
    /// Set to `true` on the frame where the benchmark terminates, signalling the
    /// app layer to call `el.exit()` after this `RedrawRequested` completes.
    pub benchmark_done: bool,
    /// Whether the most-recently-processed pacing record had `vblank_mul > 1`.
    /// Reset each frame, fed into the benchmark tick.
    any_vblank_miss_this_frame: bool,
    /// Consecutive frames whose raw `vblank_mul > 1`. Used to gate the yellow
    /// trigger so a single isolated overrun does not fire it. Reset to 0 on
    /// any on-time frame.
    miss_run: u32,
    /// Hardware GPU execution timer. Wraps a `TIMESTAMP_QUERY` `QuerySet`, is a
    /// zero-cost no-op when the adapter does not support the feature.
    gpu_timer: GpuTimer,
    /// Shader tier selected at startup, used to gate benchmark-mode animation
    /// freeze to the low-end shader only (the high-end SDF cost is position-invariant).
    gpu_tier: GpuTier,
    /// Last printed `raw_vblank_mul`, suppresses duplicate `[MICRO]` lines when
    /// two consecutive WSI deltas both reflect the same overrun event.
    last_micro_vblank_mul: u32,
    /// `VRR_ENABLED` of the target connector's CRTC (`None` when unknown).
    drm_vrr: Option<bool>,
    /// Set once the startup refresh rate has been cross-checked against the
    /// compositor's first `wp_presentation` feedback.
    refresh_verified: bool,
    /// Async DRM page-flip tracker, `None` when DRM is unavailable or the CRTC
    /// handle could not be resolved.  When present, drains `FlipRecord`s each
    /// frame to compute `flip_latency_ms = flip_ns − gpu_end_ns`.
    flip_tracker: Option<FlipTracker>,
    /// `CLOCK_MONOTONIC` nanoseconds at the moment the GPU render pass ended,
    /// derived from the resolved `TIMESTAMP_QUERY` end slot.  Stored one frame
    /// behind (matching the async readback pipeline depth) so it aligns with the
    /// `DRM_EVENT_FLIP_COMPLETE` timestamp for that same submit.
    ///
    /// `None` until the first outer timer readback completes or when
    /// `TIMESTAMP_QUERY` is unavailable.
    gpu_end_ns: Option<u64>,
    /// Set to `true` the first time `flip_tracker.healthy` transitions to `false`,
    /// so the warning is logged exactly once rather than every frame.
    flip_tracker_warned: bool,
    /// Last measured slack_ms (time from submit to presentation).
    slack_ms: f32,
    /// CPU frame time from the previous frame (milliseconds).
    ///
    /// Stored one frame behind so the PLL controller can use it as a render
    /// budget fallback when `TIMESTAMP_QUERY` is unavailable.  The current
    /// frame's `cpu_frame_ms` is not available until after `present()` returns,
    /// which is after the PLL sleep that needs the estimate.
    prev_cpu_frame_ms: f32,
    /// Software PLL controller for vblank-synchronised frame submission.
    ///
    /// `None` when `--pll` was not passed. When `Some`, [`PllController::compute_deadline`]
    /// is called every frame immediately before `get_current_texture()`, and the
    /// returned absolute deadline is issued via `clock_nanosleep(TIMER_ABSTIME)` so
    /// the GPU submit is rate-limited to the monitor refresh rate and phase-aligned
    /// to the nearest ideal vblank boundary.
    pll: Option<PllController>,
    /// Most recent PLL diagnostic from this frame's [`PllController::compute_deadline`]
    /// call.  `None` when `--pll` is inactive.  Stored so [`write_frame_log_row`]
    /// can emit the pll fields without borrowing the controller mid-frame.
    pll_diag: Option<PllDiagnostics>,
    /// Wayland `wp_presentation` feedback, `None` off-Wayland or when the
    /// compositor lacks the protocol (falls back to `get_presentation_timestamp`).
    wp: Option<WpPresentation>,
    /// Submits awaiting their `presented`/`discarded` event, keyed by feedback token.
    wp_pending: VecDeque<(u64, SubmitInfo)>,
    /// Most recent VSYNC-flagged presentation time, used as the vblank grid anchor.
    wp_vsync_ns: Option<u64>,
    /// Set once the first feedback's clock quality (`HW_CLOCK`) has been reported.
    wp_clock_reported: bool,
    /// Consecutive frames with no `wp_presentation` feedback while a request was
    /// outstanding.  Used to detect compositor restarts that silently stop
    /// delivering scanout timestamps.
    wp_starved_frames: u32,
}

/// Returns the current `CLOCK_MONOTONIC` time in nanoseconds via a direct libc
/// syscall, placing it in the same epoch as WSI/KMS presentation timestamps so
/// that `submit_ns, present_ts` produces an accurate `slack_ms` without any
/// anchor arithmetic.
///
/// Falls back to `0` only on platforms where the syscall is unavailable, the
/// caller treats `0` as `None` in the pacing filter (`gap_ms > 0.0`).
#[cfg(target_os = "linux")]
#[inline]
fn clock_monotonic_ns() -> u64 {
    // SAFETY: `timespec` is zero-initialised before the syscall writes it,
    // `CLOCK_MONOTONIC` (1) is a valid, always-present clock id on Linux.
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

#[cfg(not(target_os = "linux"))]
#[inline]
fn clock_monotonic_ns() -> u64 {
    0
}

impl<'a> State<'a> {
    /// Initialises the full wgpu stack, selects surface format and present mode,
    /// compiles the shader, and builds the render pipeline.
    ///
    /// Exits the process with a diagnostic message if the requested `--format`
    /// or `--mode` is not supported by the adapter.
    pub async fn new(
        window: Arc<Window>,
        args: Args,
        drm_info: Option<crate::drm::DrmInfo>,
    ) -> State<'a> {
        let size = window.inner_size();
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::all(),
            flags: wgpu::InstanceFlags::default(),
            memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
            backend_options: wgpu::BackendOptions::default(),
            display: None,
        });

        // Connector-pinned refresh rate is the only reliable source on multi-monitor
        // setups. winit asks the compositor, which may report a virtual 60Hz rate
        // even on a 165Hz panel. DRM talks directly to KMS and is always correct.
        //
        // The DRM value comes from the mode timings in millihertz, not the rounded
        // whole-Hz `vrefresh`: 59.94 Hz must not become 60 Hz, or the phase grid
        // drifts ~0.1% and sync_score degrades for no real reason.
        let (frame_budget_ms, refresh_source) = if let Some(mhz) = args
            .connector
            .as_deref()
            .and_then(|name| drm_info.as_ref()?.find_refresh_mhz(name))
        {
            ((1_000_000.0 / mhz as f64) as f32, "DRM mode timings")
        } else if let Some(mhz) = window
            .current_monitor()
            .and_then(|m| m.refresh_rate_millihertz())
        {
            (
                (1_000_000.0 / mhz as f64) as f32,
                "winit (compositor-reported)",
            )
        } else {
            (1000.0 / 60.0, "fallback default, 60 Hz ASSUMED")
        };

        // `VRR_ENABLED` on the connector's CRTC (None when unknown).
        let drm_vrr: Option<bool> = args
            .connector
            .as_deref()
            .and_then(|name| drm_info.as_ref()?.find_vrr_enabled(name));

        // Used to seed `prev_cpu_frame_ms` to a reasonable non-zero value before
        // the first real frame measurement is available.
        let ideal_period_ns_init = frame_budget_ms as f64 * 1_000_000.0;

        println!(
            "Frame Budget: {:.4}ms ({:.3}Hz)  source: {}",
            frame_budget_ms,
            1000.0 / frame_budget_ms,
            refresh_source,
        );

        // A variable-refresh output has no fixed vblank period, so the fixed
        // budget behind vblank_mul / phase drift / sync_score is not meaningful.
        if drm_vrr == Some(true) {
            if args.bench_secs.is_some() {
                eprintln!(
                    "Error: VRR is enabled on the target output; the fixed vblank grid used \
                     by --bench-secs is invalid under variable refresh. Disable VRR for this \
                     connector and retry."
                );
                std::process::exit(1);
            }
            eprintln!(
                "WARN: VRR is enabled on the target output; vblank_mul, phase drift and \
                 sync_score assume a fixed refresh period and are NOT reliable."
            );
        }

        let surface = instance.create_surface(Arc::clone(&window)).unwrap();
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                compatible_surface: Some(&surface),
                ..Default::default()
            })
            .await
            .unwrap();

        let timestamp_features = match adapter.get_info().device_type {
            wgpu::DeviceType::DiscreteGpu => {
                adapter.features()
                    & (wgpu::Features::TIMESTAMP_QUERY
                        | wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS)
            }
            _ => wgpu::Features::empty(),
        };

        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                // TIMESTAMP_QUERY: outer render-pass timer (shader time).
                // TIMESTAMP_QUERY_INSIDE_ENCODERS: encoder brackets for driver
                // overhead and DMA resolve time. Both degrade silently if absent.
                required_features: timestamp_features,
                ..Default::default()
            })
            .await
            .unwrap();

        let caps = surface.get_capabilities(&adapter);
        let surface_format = resolve_surface_format(&caps, args.format.as_deref());
        let present_mode = resolve_present_mode(&caps, args.mode.as_deref());

        println!("Surface Format: {:?}", surface_format);
        println!("Present Mode: {:?}", present_mode);
        println!(
            "Frame Latency: {} (desired_maximum_frame_latency)",
            args.latency
        );

        if present_mode == wgpu::PresentMode::Fifo {
            println!("NOTE: In Fifo mode, the driver and compositor handle synchronization");
            println!(
                "      internally. Frame pacing is controlled via the display refresh cycle.\n"
            );
        }

        println!("MODE EXPLANATIONS:");
        println!("  - Fifo: Standard VSync. Blocks CPU until the next monitor refresh.");
        println!("  - Mailbox: Triple Buffering. Never blocks, replaces the last waiting frame.");
        println!("  - Immediate: Uncapped. Renders as fast as possible, may cause tearing.\n");

        // Warn once if the backend does not support WSI-domain timestamps.
        // In that case jitter/FTV fall back to CPU Instant deltas, which are
        // schedulable by compositor tricks such as max_render_time.
        let wp = WpPresentation::new(&window);
        let hw_timestamps_available = if wp.is_some() {
            println!(
                "Presentation timestamps: wp_presentation bound; scanout accuracy \
                 (HW_CLOCK) is verified on the first feedback"
            );
            true
        } else {
            // `adapter.get_presentation_timestamp()` is only a clock read taken
            // after present(): a CPU timestamp, not a scanout time. It is
            // deliberately not used as a substitute.
            eprintln!(
                "WARN: wp_presentation unavailable (not Wayland, or protocol/clock \
                 unsupported): no scanout timestamps. jitter/FTV use CPU timers \
                 (compositor-schedulable) and --frame-log is disabled."
            );
            false
        };

        let gpu_timer = GpuTimer::new(&device, &queue);
        if gpu_timer.is_available() {
            println!("GPU timestamps:          available (TIMESTAMP_QUERY, hardware-accurate)");
        } else {
            eprintln!(
                "WARN: TIMESTAMP_QUERY not supported, gpu_time_ms absent from frame logs. \
                 Cannot distinguish GPU budget overrun from compositor buffer-hold."
            );
        }
        if gpu_timer.is_micro_available() {
            println!(
                "GPU micro-timings:       available (driver/shader/resolve breakdown on vblank miss)"
            );
        }

        let cmd_line = std::env::args().collect::<Vec<_>>().join(" ");
        let mut raw_header = format!("Command: {}\n", cmd_line);

        if let Some(drm) = crate::drm::query() {
            for c in &drm.connectors {
                if let Some(m) = &c.active_mode {
                    let vrr = match c.vrr_enabled {
                        Some(true) => " (VRR: On)",
                        Some(false) => " (VRR: Off)",
                        None => "",
                    };
                    raw_header.push_str(&format!(
                        "{}: {}x{} @ {:.3}Hz{}\n",
                        c.name,
                        m.width,
                        m.height,
                        m.refresh_mhz as f64 / 1000.0,
                        vrr
                    ));
                }
            }
        }
        raw_header.push_str(&format!("Surface Format: {:?}\n", surface_format));
        raw_header.push_str(&format!("Present Mode: {:?}\n", present_mode));
        raw_header.push_str(&format!(
            "GPU Timestamps: {}\n",
            if gpu_timer.is_available() {
                "available"
            } else {
                "unavailable"
            }
        ));

        let write_info = |base_path: &str, content: &str| {
            let path = std::path::Path::new(base_path);
            let stem = path.file_stem().unwrap_or_default().to_string_lossy();
            let parent = path.parent().unwrap_or_else(|| std::path::Path::new(""));
            let info_path = parent.join(format!("{}-info.txt", stem));
            if let Ok(mut f) = std::fs::File::create(info_path) {
                let _ = write!(f, "{}", content);
            }
        };

        let csv_file = args.csv.as_ref().map(|path| {
            write_info(path, &raw_header);
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .unwrap();
            let _ = writeln!(f, "FPS,MIN,MAX,LOW_1,JITTER,DROPPED,FTV,TS_SOURCE");
            f
        });

        let json_file = args.json.as_ref().map(|path| {
            write_info(path, &raw_header);
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .unwrap()
        });

        // Only open the frame log when the backend can supply hardware timestamps,
        // silently skip it otherwise to avoid writing a file full of CPU-derived
        // data that would be misleading under the per-frame pacing contract.
        let frame_log_file = args.frame_log.as_ref().and_then(|path| {
            if !hw_timestamps_available {
                eprintln!(
                    "WARN: --frame-log requested but backend has no HW timestamps, skipping"
                );
                return None;
            }
            write_info(path, &raw_header);
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .unwrap();
            let _ = writeln!(f, "# schema:2 frame,cube_count,ts_ns,delta_ms,ideal_ms,drift_ms,drift_ns,vblank_mul,sync[,ipc_delta_ms][,cpu_frame_ms][,slack_ms][,gpu_time_ms][,pll_error_ns][,pll_sleep_ns][,pll_deadline_ns][,pll_budget_ns][,pll_lock]");
            Some(f)
        });

        // In benchmark mode the initial cube count is always 1, the machine
        // drives `current_cubes` forward from there.
        let initial_cube_count = if args.bench_secs.is_some() {
            1
        } else {
            args.cubes
        };
        let initial_uniforms = ShaderUniforms::from_args(&args, initial_cube_count);
        let uniform_binding = UniformBinding::new(&device, &initial_uniforms);

        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: surface_format,
            width: size.width,
            height: size.height,
            present_mode,
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
            desired_maximum_frame_latency: args.latency,
        };
        surface.configure(&device, &config);

        let gpu_tier = GpuTier::resolve(&adapter, args.shader.as_deref());
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: None,
            source: wgpu::ShaderSource::Wgsl(std::borrow::Cow::Borrowed(gpu_tier.shader_source())),
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[Some(&uniform_binding.layout)],
            immediate_size: 0,
        });

        let render_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: None,
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: config.format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let flip_tracker = drm_info.as_ref().and_then(|info| {
            let crtc = info.primary_crtc?;
            let tracker = FlipTracker::new(&info.dev_path, crtc);
            if tracker.is_some() {
                println!(
                    "Flip tracker:            active  (DRM_EVENT_CRTC_SEQUENCE, CLOCK_MONOTONIC)"
                );
            } else {
                eprintln!(
                    "WARN: DRM flip tracker could not start, flip_latency_ms will be absent from logs."
                );
            }
            tracker
        });

        let benchmark = args
            .bench_secs
            .map(|secs| {
                BenchmarkState::new(secs, args.bench_warmup, args.bench_max)
                    .with_sync_threshold(args.bench_sync)
                    .with_sync_room(args.bench_sync_room)
            });

        let pll = if args.pll {
            let ctrl = PllController::new(frame_budget_ms);
            println!(
                "PLL scheduler:           active  \
                 (PI controller, clock_nanosleep TIMER_ABSTIME)"
            );
            if args
                .mode
                .as_deref()
                .map(|m| m.eq_ignore_ascii_case("fifo"))
                .unwrap_or(false)
            {
                eprintln!(
                    "WARN: --pll with --mode fifo has limited effect; \
                     the driver absorbs the vblank wait inside get_current_texture(). \
                     Use --mode mailbox or --mode immediate for full PLL control."
                );
            }
            Some(ctrl)
        } else {
            None
        };

        let now = std::time::Instant::now();
        Self {
            surface,
            device,
            queue,
            config,
            window,
            render_pipeline,
            uniform_binding,
            start_time: now,
            last_frame_time: now,
            last_pres_ts: None,
            metrics: FrameMetrics::new(frame_budget_ms),
            pacing: {
                let analyzer = PacingAnalyzer::new(frame_budget_ms);
                // FRAME_TEST_NOMINAL_GRID=1 grades against the mode's nominal period instead
                if std::env::var_os("FRAME_TEST_NOMINAL_GRID").is_some() {
                    analyzer
                } else {
                    analyzer.with_period_tracking()
                }
            },
            csv_file,
            json_file,
            frame_log_file,
            args,
            current_uniforms: initial_uniforms,
            stutter_decay: 0.0,
            vblank_mul_ema: 1.0,
            pacing_decay: 0.0,
            benchmark,
            benchmark_done: false,
            any_vblank_miss_this_frame: false,
            miss_run: 0,
            gpu_timer,
            gpu_tier,
            last_micro_vblank_mul: 0,
            drm_vrr,
            refresh_verified: false,
            flip_tracker,
            gpu_end_ns: None,
            flip_tracker_warned: false,
            slack_ms: 0.0,
            prev_cpu_frame_ms: (ideal_period_ns_init * 0.5 / 1_000_000.0) as f32,
            pll,
            pll_diag: None,
            wp,
            wp_pending: VecDeque::new(),
            wp_vsync_ns: None,
            wp_clock_reported: false,
            wp_starved_frames: 0,
        }
    }

    /// One-shot cross-check of the startup refresh rate against the `refresh`
    /// the compositor reports (via `wp_presentation`) for the output this surface
    /// is actually on.
    ///
    /// The grid is deliberately not re-tuned mid-run: changing the period after
    /// samples were taken would split the dataset. A disagreement is reported, and
    /// in `--bench-secs` mode it aborts, because a wrong period makes `vblank_mul`
    /// and every phase metric meaningless.
    fn verify_refresh(&mut self) {
        // Relative disagreement above which the grid is considered wrong
        // (60 vs 59.94 Hz is 0.1%, so it is caught).
        const REFRESH_TOLERANCE: f64 = 0.0005;

        if self.refresh_verified {
            return;
        }
        let Some(refresh_ns) = self.wp.as_ref().and_then(|w| w.last_refresh_ns()) else {
            return;
        };
        self.refresh_verified = true;
        let bench = self.args.bench_secs.is_some();
        let budget_ms = self.metrics.frame_budget_ms as f64;

        if refresh_ns == 0 {
            eprintln!(
                "WARN: compositor reports refresh=0 (variable refresh or unknown period) for \
                 this output; the fixed vblank grid cannot be cross-checked."
            );
            // DRM explicitly saying VRR is off means 0 is just "unknown": warn only.
            if bench && self.drm_vrr != Some(false) {
                eprintln!(
                    "Error: refusing --bench-secs on an output with unknown/variable refresh. \
                     Disable VRR, or pass --connector so DRM can confirm it is off."
                );
                std::process::exit(1);
            }
            return;
        }

        let wp_ms = refresh_ns as f64 / 1_000_000.0;
        let rel = (wp_ms - budget_ms).abs() / wp_ms;
        if rel > REFRESH_TOLERANCE {
            eprintln!(
                "WARN: refresh mismatch: using {:.4}ms ({:.3}Hz) but the compositor reports \
                 {:.4}ms ({:.3}Hz) for this output. Phase drift, vblank_mul and sync_score \
                 will be wrong. Pass --connector for the output the window is on.",
                budget_ms,
                1000.0 / budget_ms,
                wp_ms,
                1000.0 / wp_ms,
            );
            if bench {
                eprintln!("Error: refusing --bench-secs with a mismatched refresh period.");
                std::process::exit(1);
            }
        } else {
            println!(
                "Refresh check:           compositor reports {:.3}Hz, matches frame budget",
                1000.0 / wp_ms
            );
        }
    }

    /// Encodes and submits one frame, then updates per-frame timing metrics.
    ///
    /// Returns `false` when the frame was skipped due to a surface error that
    /// cannot be recovered within this call (`Timeout`, `OutOfMemory`).
    /// `Outdated` and `Lost` are handled internally via reconfigure.
    /// `Suboptimal` renders into the valid-but-non-ideal texture and triggers a
    /// deferred reconfigure after `present()` so the submission pipeline is not
    /// interrupted mid-flight.
    pub fn render(&mut self) -> bool {
        // Snapshot before acquire so delta excludes swapchain stall
        let frame_start = std::time::Instant::now();
        let total_frame_delta = frame_start
            .duration_since(self.last_frame_time)
            .as_secs_f32()
            * 1000.0;
        self.last_frame_time = frame_start;
        self.verify_refresh();

        // RED  (stutter_decay):  severe regime, EMA(vblank_mul) > 1.15.
        //   Lingers ~45 frames so a bad run leaves a long-lasting red ghost.
        const STUTTER_DECAY_RATE: f32 = 1.0 / 45.0;
        // YELLOW (pacing_decay): sustained miss run, not a single vblank miss.
        //   Fades quickly (~30 frames) so it reads as a momentary ping, not an alarm.
        const PACING_DECAY_RATE: f32 = 1.0 / 30.0;
        // EMA smoothing: α=0.02 gives a ~35-frame half-life. Slower than 0.05
        // so a single stray overrun moves the EMA by only ~2%, not ~5%, and a
        // scheduler hiccup cannot drag it over the threshold on its own.
        const PACING_EMA_ALPHA: f32 = 0.02;
        // Fire red once the rolling mean vblank cost exceeds 1.15×.
        // 1.15 corresponds to roughly 1 dropped frame every 7 frames, a
        // clearly degraded regime without penalising isolated one-off drops.
        const PACING_EMA_THRESHOLD: f32 = 1.15;
        // Consecutive raw vblank misses required before the yellow trigger
        // fires. A one-off 2× frame from scheduler noise needs a second miss
        // adjacent to it to count.
        const YELLOW_MISS_RUN: u32 = 2;

        // Decay both markers unconditionally, trigger paths only set them to 1.0.
        // stutter_decay (red) is set in the HW pacing block below on EMA breach,
        // or in the CPU fallback on threshold breach.
        // pacing_decay (yellow) is set once a consecutive run of misses crosses
        // YELLOW_MISS_RUN.
        self.stutter_decay = (self.stutter_decay - STUTTER_DECAY_RATE).max(0.0);
        self.pacing_decay = (self.pacing_decay - PACING_DECAY_RATE).max(0.0);
        self.any_vblank_miss_this_frame = false;

        // Flush pending wgpu callbacks (including the map_async completion for the
        // previous frame's timestamp readback) before draining the gpu_timer state
        // machine. With latency=1 the swapchain does not block long enough for the
        // Vulkan driver to fire the callback on its own, a non-blocking Poll here
        // guarantees the Mapped state is visible to gpu_timer.poll() below without
        // stalling the CPU.
        let _ = self.device.poll(wgpu::PollType::Poll);

        // Drain the async readback from the previous frame. Must happen before
        // resolve() overwrites the readback buffer with frame N-1's queries.
        self.gpu_timer.poll();
        let gpu_time_ms = self.gpu_timer.last_gpu_time_ms();
        let micro = self.gpu_timer.last_micro_timings();

        // Update gpu_end_ns from the readback timestamp captured inside poll().
        // This is used one frame later by the flip tracker to compute
        // flip_latency_ms = flip_ns − gpu_end_ns.
        if let Some(ns) = self.gpu_timer.last_gpu_end_ns() {
            self.gpu_end_ns = Some(ns);
        }

        // Warn once if the flip thread exited (compositor restart, TTY switch).
        if self
            .flip_tracker
            .as_ref()
            .is_some_and(|ft| !ft.healthy.load(std::sync::atomic::Ordering::Acquire))
            && !self.flip_tracker_warned
        {
            eprintln!(
                "WARN: DRM flip tracker thread exited; flip_latency_ms suspended. \
         Likely cause: compositor restart or TTY switch."
            );
            self.flip_tracker_warned = true;
        }

        // Drain the most recent flip event.  `flip_ns` is a hardware vblank
        // timestamp used to anchor both the PLL grid and the PacingAnalyzer phase
        // grid to the real CLOCK_MONOTONIC scanout epoch.  `flip_latency_ms` is
        // the compositor scheduling tax (GPU end -> KMS scanout start) logged per
        // frame.  Both are derived from the same FlipRecord so only one queue pop
        // is needed.
        let flip_record = self
            .flip_tracker
            .as_ref()
            .filter(|ft| ft.healthy.load(std::sync::atomic::Ordering::Acquire))
            .and_then(|ft| ft.queue.lock().ok())
            .and_then(|mut q| q.pop_front());

        // Hardware vblank timestamp forwarded to PacingAnalyzer and PllController
        // to anchor their phase grids.  `None` when FlipTracker is inactive.
        let hw_vblank_ns: Option<u64> =
            flip_record.as_ref().map(|r| r.flip_ns).or(self.wp_vsync_ns);

        let flip_latency_ms: Option<f32> =
            flip_record
                .zip(self.gpu_end_ns)
                .and_then(|(record, gpu_end)| {
                    let latency_ns = record.flip_ns.saturating_sub(gpu_end);
                    let latency_ms = latency_ns as f32 / 1_000_000.0;
                    let ceiling_ms = self.metrics.frame_budget_ms * 2.0;
                    (latency_ms >= 0.0 && latency_ms < ceiling_ms).then_some(latency_ms)
                });

        // Write time in one upload before acquire.
        self.current_uniforms.time = self.start_time.elapsed().as_secs_f32();
        self.current_uniforms.stutter_decay = self.stutter_decay;
        self.current_uniforms.pacing_decay = self.pacing_decay;
        self.uniform_binding
            .write(&self.queue, &self.current_uniforms);

        // ── PLL pre-submit sleep ──────────────────────────────────────────────
        // The controller computes an absolute CLOCK_MONOTONIC deadline:
        //
        //   deadline = next_vblank - render_budget - PI_correction(phase_drift)
        //
        // sleeping until that instant rate-limits the loop to one frame per
        // vblank period and aligns the submit phase so the finished buffer
        // arrives at the compositor just before the vblank edge.
        //
        // `hw_vblank_ns` seeds the grid from a real hardware vblank edge so the
        // deadline targets the correct vblank boundary rather than an arbitrary
        // `now % period` snap that may be half a period off.
        //
        // Inputs are all from the *previous* frame: the current frame's
        // presentation timestamp has not been sampled yet (that happens after
        // present() below), so one-frame-lag feedback is the only option.
        // This matches how all real-world PLLs operate.
        //
        // A vblank miss resets the integrator so wound-up correction from the
        // overrun does not fight the recovery on the next frame, and resets the
        // grid anchor so it re-snaps to the next hardware vblank rather than
        // continuing to reference a stale pre-miss position.
        self.pll_diag = self.pll.as_mut().map(|ctrl| {
            if self.any_vblank_miss_this_frame {
                ctrl.reset();
            }
            let diag = ctrl.compute_deadline(
                self.pacing.last_phase_drift_ns(),
                self.pacing.last_vblank_mul(),
                hw_vblank_ns,
                gpu_time_ms,
                self.prev_cpu_frame_ms,
            );
            crate::pll::sleep_until(diag.deadline_ns);
            diag
        });

        // Acquire the next swapchain image, handling every outcome explicitly.
        //
        // `Suboptimal` still carries a valid texture and is rendered into so the
        // frame metrics pipeline does not see a spurious dropped frame, the surface
        // is reconfigured after `present()` so the submission pipeline is not
        // interrupted mid-flight.
        //
        // `Outdated` / `Lost` reconfigure immediately and skip the frame to avoid
        // submitting work against a torn/undefined surface.
        //
        // `Timeout` / `Occluded` / `Validation` are unrecoverable within this call,
        // skip and let the next `RedrawRequested` retry.
        let (output, suboptimal) = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame) => (frame, false),
            wgpu::CurrentSurfaceTexture::Suboptimal(frame) => (frame, true),
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.surface.configure(&self.device, &self.config);
                return false;
            }
            wgpu::CurrentSurfaceTexture::Timeout
            | wgpu::CurrentSurfaceTexture::Occluded
            | wgpu::CurrentSurfaceTexture::Validation => {
                return false;
            }
        };

        let view = output
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());

        // Resolve frame N-1's timestamp queries before the render pass overwrites
        // the query set with frame N's timestamps. Both ops are in the same submit
        // so the GPU sees them in order: [resolve N-1] → [render pass N].
        self.gpu_timer.resolve(&mut encoder);

        // MICRO_SLOT_SUBMIT_PRE: marks when the GPU starts processing this
        // command buffer. Gap to PASS_BEGIN = driver submission latency.
        self.gpu_timer.write_pre_pass(&mut encoder);

        {
            let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                timestamp_writes: self.gpu_timer.timestamp_writes(),
                ..Default::default()
            });
            rpass.set_pipeline(&self.render_pipeline);
            rpass.set_bind_group(0, &self.uniform_binding.bind_group, &[]);
            rpass.draw(0..4, 0..1);
        }

        // MICRO_SLOT_RESOLVE_END: written after the render pass and the micro
        // query-set resolve. Gap to PASS_END = GPU DMA + PCIe copy overhead.
        self.gpu_timer.write_post_resolve(&mut encoder);

        self.queue.submit(std::iter::once(encoder.finish()));
        // Arm the async map for the resolve just submitted. The result becomes
        // available the next time gpu_timer.poll() runs (top of next frame).
        self.gpu_timer.arm_readback();
        // Capture CPU-domain submit timestamp immediately after the driver has
        // accepted the command buffer. Uses CLOCK_MONOTONIC directly via libc so
        // the value is in the same nanosecond epoch as WSI presentation timestamps
        // without any anchor arithmetic or accumulated error.
        let cpu_submit_ns = clock_monotonic_ns();
        // Feedback must be requested before the commit that present() performs.
        let wp_token = self.wp.as_mut().map(|w| w.request_feedback());
        output.present();
        // Deferred reconfigure: surface was `Suboptimal` on this frame's acquire.
        // Reconfiguring after `present()` ensures the submitted command buffer
        // targets a consistent surface configuration, avoiding a validation error
        // on backends that forbid reconfiguring a surface with in-flight work.
        if suboptimal {
            self.surface.configure(&self.device, &self.config);
        }
        let cpu_frame_ms = frame_start.elapsed().as_secs_f32() * 1000.0;
        self.prev_cpu_frame_ms = cpu_frame_ms;

        let this_submit = SubmitInfo {
            cpu_frame_ms,
            cpu_submit_ns,
            gpu_time_ms,
            micro,
            flip_latency_ms,
        };

        // Presentation samples to ingest this frame: (presented_ns, submit data,
        // vsync-flag). These are compositor-reported scanout times (HW_CLOCK) for
        // earlier submits (0..n per call), empty when wp_presentation is absent.
        let wp_active = self.wp.is_some();
        let mut samples: Vec<(u64, SubmitInfo, bool)> = Vec::new();
        let mut pending_evicted = false;
        if let Some(token) = wp_token {
            self.wp_pending.push_back((token, this_submit));
            while self.wp_pending.len() > 64 {
                self.wp_pending.pop_front();
                pending_evicted = true;
            }
        }
        if pending_evicted {
            self.last_pres_ts = None;
        }
        if let Some(wp) = self.wp.as_mut() {
            let events = wp.poll();
            if events.is_empty() && wp_token.is_some() {
                self.wp_starved_frames = self.wp_starved_frames.saturating_add(1);
                if self.wp_starved_frames == 240 && self.args.bench_secs.is_some() {
                    eprintln!(
                        "WARN: no wp_presentation feedback for 240 frames; compositor \
                         likely restarted. Benchmark results after this point are not \
                         hardware-timed."
                    );
                }
            } else {
                self.wp_starved_frames = 0;
            }
            for ev in events {
                match ev {
                    PresentEvent::Presented {
                        token,
                        present_ns,
                        flags,
                        ..
                    } => {
                        let mut matched = None;
                        while let Some((t, info)) = self.wp_pending.pop_front() {
                            if t == token {
                                matched = Some(info);
                                break;
                            }
                            self.last_pres_ts = None;
                        }
                        let Some(info) = matched else {
                            self.last_pres_ts = None;
                            continue;
                        };
                        let hw_clock = flags & WP_FLAG_HW_CLOCK != 0;
                        if !self.wp_clock_reported {
                            self.wp_clock_reported = true;
                            if hw_clock {
                                println!(
                                    "wp_presentation clock:   HW_CLOCK set (kernel \
                                     page-flip time, true scanout)"
                                );
                            } else if self.args.allow_sw_timestamps {
                                eprintln!(
                                    "WARN: compositor did not set HW_CLOCK; timestamps \
                                     are software-sampled and include compositor CPU \
                                     jitter (--allow-sw-timestamps)."
                                );
                            } else {
                                eprintln!(
                                    "WARN: compositor did not set HW_CLOCK; its \
                                     timestamps are software-sampled, not scanout \
                                     times. Discarding them (no pacing data). Pass \
                                     --allow-sw-timestamps to use them anyway."
                                );
                            }
                        }
                        if hw_clock || self.args.allow_sw_timestamps {
                            let vsync = hw_clock && flags & WP_FLAG_VSYNC != 0;
                            samples.push((present_ns, info, vsync));
                        } else {
                            // Break the delta chain so no interval spans a gap.
                            self.last_pres_ts = None;
                        }
                    }
                    PresentEvent::Discarded { token } => {
                        let before = self.wp_pending.len();
                        self.wp_pending.retain(|(t, _)| *t != token);
                        if self.wp_pending.len() != before {
                            self.last_pres_ts = None;
                        }
                    }
                }
            }
        } else {
            // No scanout timestamps exist without wp_presentation, a clock read
            // after present() would be a CPU timestamp, so none is fabricated.
            // Threshold breach is the only coarse proxy available.
            self.last_pres_ts = None;
            if total_frame_delta > self.args.threshold {
                self.stutter_decay = 1.0;
            }
        }

        let samples_empty = samples.is_empty();
        let mut wsi_delta_ms: Option<f32> = None;
        let mut pacing_record = None;
        for (now_ns, sub, vsync) in samples {
            // A VSYNC-flagged presentation time is a true vblank edge.
            let anchor = vsync.then_some(now_ns).or(hw_vblank_ns);
            if vsync {
                self.wp_vsync_ns = Some(now_ns);
            }
            let delta = self.last_pres_ts.map(|prev| {
                // nanoseconds → milliseconds, saturating_sub guards against
                // monotonic clock resets on suspend/resume cycles.
                now_ns.saturating_sub(prev) as f32 / 1_000_000.0
            });
            self.last_pres_ts = Some(now_ns);

            // Compute a raw vblank multiplier directly from the WSI delta
            // before feeding it into the pacing analyzer. The analyzer may
            // discard this frame (first frame, clock discontinuity, or
            // delta > 3×ideal_ms on a severe GPU overrun), but the micro-
            // stutter diagnosis must fire unconditionally on any missed vblank.
            let ideal_ms = self.metrics.frame_budget_ms;
            let raw_vblank_mul = if let Some(d) = delta {
                if d > ideal_ms * 1.25 {
                    (d / ideal_ms).round() as u32
                } else {
                    1
                }
            } else {
                1
            };

            // Suppress [MICRO] output for the first 3 seconds after startup.
            // The outer GPU timer lags one frame on cold start so shader_ms
            // reads 0.00ms, producing misleading DRIVER STALL labels that are
            // purely an artefact of the readback pipeline warming up.
            const MICRO_WARMUP_SECS: f32 = 3.0;

            if raw_vblank_mul > 1 {
                if let Some(m) = sub.micro {
                    let elapsed = self.start_time.elapsed().as_secs_f32();
                    // Print only when vblank_mul changes value: suppresses the
                    // duplicate that appears when two consecutive WSI deltas both
                    // reflect the same overrun (overrun frame + recovery frame).
                    if elapsed >= MICRO_WARMUP_SECS && raw_vblank_mul != self.last_micro_vblank_mul
                    {
                        let cause = if m.driver_overhead_ms > 2.0 {
                            "DRIVER STALL"
                        } else if m.resolve_ms > 0.3 {
                            "RESOLVE/DMA SPIKE"
                        } else {
                            "SHADER OVERRUN"
                        };
                        eprintln!(
                            "[MICRO] vblank×{} - {} \
                             (driver {:.2}ms  shader {:.2}ms  resolve {:.2}ms  total {:.2}ms)",
                            raw_vblank_mul,
                            cause,
                            m.driver_overhead_ms,
                            m.shader_ms,
                            m.resolve_ms,
                            m.total_ms,
                        );
                    }
                    self.last_micro_vblank_mul = raw_vblank_mul;
                }
            } else {
                self.last_micro_vblank_mul = 0;
            }

            // Track a run of consecutive raw misses so a single isolated 2×
            // frame (scheduler hiccup, one-off overrun) does not fire the
            // yellow trigger. A second miss on the next frame promotes the
            // run to the trigger threshold.
            if raw_vblank_mul > 1 {
                self.miss_run = self.miss_run.saturating_add(1);
            } else {
                self.miss_run = 0;
            }

            // Feed the raw timestamp into the pacing analyzer before the
            // 500ms tick gate so every individual frame's phase drift and
            // sync score are captured and logged at full frame resolution.
            let mut rec = self.pacing.push(
                now_ns,
                anchor,
                Some(sub.cpu_frame_ms),
                Some(sub.cpu_submit_ns),
                sub.gpu_time_ms,
                sub.micro,
                sub.flip_latency_ms,
            );

            // `push()` pairs slack with the *previous* submit, with feedback
            // arriving per-frame the matching submit is known exactly.
            if wp_active {
                if let Some(r) = rec.as_mut() {
                    let gap = now_ns.saturating_sub(sub.cpu_submit_ns) as f32 / 1_000_000.0;
                    r.slack_ms = (gap > 0.0 && gap < r.ideal_ms * 5.0).then_some(gap);
                }
            }

            if let Some(record) = &rec {
                if let Some(s) = record.slack_ms {
                    self.slack_ms = s;
                }
                let live_cube_count = self
                    .benchmark
                    .as_ref()
                    .map_or(self.args.cubes, |b| b.current_cubes);
                write_frame_log_row(
                    &mut self.frame_log_file,
                    record,
                    live_cube_count,
                    self.pll_diag.as_ref(),
                );
                if let Some(bench) = self.benchmark.as_mut() {
                    bench.observe_sync(record.sync_score);
                }

                // Yellow fires only once the consecutive-miss run crosses the
                // threshold, so a single isolated overrun is filtered out.
                if self.miss_run >= YELLOW_MISS_RUN {
                    self.pacing_decay = 1.0;
                    self.any_vblank_miss_this_frame = true;
                }
            }

            self.vblank_mul_ema = PACING_EMA_ALPHA * raw_vblank_mul as f32
                + (1.0 - PACING_EMA_ALPHA) * self.vblank_mul_ema;
            if self.vblank_mul_ema > PACING_EMA_THRESHOLD {
                self.stutter_decay = 1.0;
            }

            if rec.is_some() {
                pacing_record = rec;
            }

            wsi_delta_ms = delta.filter(|&ms| ms > 0.0 && ms < 1000.0);
        }

        let presentation_ts: Option<u64> = self.last_pres_ts.filter(|_| wsi_delta_ms.is_some());

        let sync_score = pacing_record
            .as_ref()
            .map(|r| r.sync_score)
            .unwrap_or(self.current_uniforms.sync_score);

        self.metrics.sync_scores.push_back(sync_score);
        if self.metrics.sync_scores.len() > self.metrics.sync_scores.capacity() {
            self.metrics.sync_scores.pop_front();
        }

        if let Some(stats) = self.metrics.push(
            total_frame_delta,
            self.args.threshold,
            frame_start,
            presentation_ts,
        ) {
            write_csv_row(&mut self.csv_file, &stats);
            write_json_row(&mut self.json_file, &stats);

            // In benchmark mode the cube count may have been updated mid-step,
            // always read from the state machine so the uniform stays in sync.
            let live_cube_count = self
                .benchmark
                .as_ref()
                .map_or(self.args.cubes, |b| b.current_cubes);

            self.current_uniforms = ShaderUniforms::with_metrics(
                &self.args,
                live_cube_count,
                stats.current_fps,
                stats.min_fps,
                stats.max_fps,
                stats.low_1_fps,
                stats.jitter,
                stats.dropped_frames,
                stats.ftv,
                self.start_time.elapsed().as_secs_f32(),
                self.stutter_decay,
                self.pacing_decay,
                self.gpu_timer.last_gpu_time_ms().unwrap_or(0.0),
                pacing_record
                    .as_ref()
                    .map(|r| r.sync_score)
                    .unwrap_or(self.current_uniforms.sync_score),
                cpu_frame_ms,
                self.slack_ms,
                stats.sync_var,
            );

            self.uniform_binding
                .write(&self.queue, &self.current_uniforms);
        }
        // ── Benchmark tick ────────────────────────────────────────────────────
        // Runs after the uniforms are updated so the last frame of a step still
        // renders the correct cube count before the machine advances.
        if let Some(bench) = self.benchmark.as_mut() {
            // Give the EMA time to converge at the start of each measurement
            // window before any trigger can fire. The previous cube count's
            // EMA is already reset at the step boundary, but a fresh 1.0 seed
            // needs ~30 frames at α=0.02 before it reacts meaningfully to a
            // real 2× frame.
            const EMA_WARMUP_FRAMES: u32 = 30;

            let was_measuring = bench.is_measuring();
            let prev_cubes = bench.current_cubes;
            let in_ema_warmup = bench.measured_frames() < EMA_WARMUP_FRAMES;

            let miss_for_tick = !samples_empty && !in_ema_warmup && self.any_vblank_miss_this_frame;
            let pacing_for_tick = if samples_empty || in_ema_warmup {
                0.0
            } else {
                self.pacing_decay
            };
            let stutter_for_tick = if samples_empty || in_ema_warmup {
                0.0
            } else {
                self.stutter_decay
            };
            let just_done = bench.tick(
                pacing_for_tick,
                stutter_for_tick,
                self.vblank_mul_ema,
                miss_for_tick,
            );

            if just_done {
                self.benchmark_done = true;
            } else {
                // Step boundary crossed: discard pressure state that belonged
                // to the previous cube count, otherwise a red/yellow pulse at
                // the tail of step N fires the trigger on the first measured
                // frame of step N+1 before any of its own data exists.
                if bench.current_cubes != prev_cubes {
                    self.pacing_decay = 0.0;
                    self.stutter_decay = 0.0;
                    self.vblank_mul_ema = 1.0;
                    self.last_micro_vblank_mul = 0;
                    self.miss_run = 0;
                }
                // Hot-patch the cube count in the live uniform without waiting
                // for the next 500ms metrics tick.
                let new_count = bench.current_cubes;
                if self.current_uniforms.cube_count != new_count {
                    self.current_uniforms.cube_count = new_count;
                    self.uniform_binding
                        .write(&self.queue, &self.current_uniforms);
                }

                // Freeze animation during measurement windows on the low-end
                // shader only.  The OBB early-exit cost varies with cube
                // positions, freezing eliminates that variance so GPU cost is
                // strictly proportional to cube_count.  The high-end SDF loop
                // is position-invariant so freezing is not needed there.
                if self.gpu_tier == GpuTier::LowEnd {
                    let target_speed = if was_measuring { 0.0 } else { self.args.speed };
                    if self.current_uniforms.speed != target_speed {
                        self.current_uniforms.speed = target_speed;
                        self.uniform_binding
                            .write(&self.queue, &self.current_uniforms);
                    }
                }
            }
        }

        true
    }
}

/// Resolves the surface format from caps, exiting with diagnostics on mismatch.
fn resolve_surface_format(
    caps: &wgpu::SurfaceCapabilities,
    requested: Option<&str>,
) -> wgpu::TextureFormat {
    match requested {
        Some(req) => {
            match caps
                .formats
                .iter()
                .find(|f| format!("{:?}", f).eq_ignore_ascii_case(req))
            {
                Some(&f) => f,
                None => {
                    println!("Error: Invalid or unsupported format '{}'", req);
                    println!("Available formats for this surface:");
                    for f in &caps.formats {
                        println!("  {:?}", f);
                    }
                    std::process::exit(1);
                }
            }
        }
        None => caps
            .formats
            .iter()
            .find(|&&f| f == wgpu::TextureFormat::Bgra8UnormSrgb)
            .copied()
            .unwrap_or(caps.formats[0]),
    }
}

/// Resolves the present mode from caps, exiting with diagnostics on mismatch.
fn resolve_present_mode(
    caps: &wgpu::SurfaceCapabilities,
    requested: Option<&str>,
) -> wgpu::PresentMode {
    if let Some(req) = requested {
        let selected = match req.to_lowercase().as_str() {
            "mailbox" => Some(wgpu::PresentMode::Mailbox),
            "immediate" => Some(wgpu::PresentMode::Immediate),
            "fifo" => Some(wgpu::PresentMode::Fifo),
            _ => None,
        };

        return match selected {
            Some(m) if caps.present_modes.contains(&m) => m,
            _ => {
                println!("Error: Invalid or unsupported present mode '{}'", req);
                println!("Available present modes for this surface:");
                for m in &caps.present_modes {
                    println!("  {:?}", m);
                }
                std::process::exit(1);
            }
        };
    }

    if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
        wgpu::PresentMode::Mailbox
    } else if caps.present_modes.contains(&wgpu::PresentMode::Immediate) {
        wgpu::PresentMode::Immediate
    } else {
        wgpu::PresentMode::Fifo
    }
}
