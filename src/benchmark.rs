use std::time::{Duration, Instant};

/// Trigger that ended a benchmark step early.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchTrigger {
    /// One frame stayed on screen [`FREEZE_MS`] longer than usual.
    Freeze,
    /// The red filled diamond, visible stutter, stayed lit for [`RED_HOLD_SECS`].
    Red,
    /// The step's mean sync score fell below the `--bench-sync` threshold. Unlike freeze and
    /// red this is judged on the whole measurement window, not on a streak of frames.
    Sync,
}

/// Outcome of one completed benchmark step.
#[derive(Debug, Clone)]
pub struct BenchStepResult {
    pub cube_count: u32,
    /// How many seconds the measurement window ran (excluding warmup).
    pub measured_secs: f32,
    pub trigger: Option<BenchTrigger>,
}

/// Composite score produced at the end of a benchmark sweep.
///
/// # Formula
///
/// ```text
/// score = (clean_cubes × POINTS_PER_CLEAN_CUBE)
///       + (trigger_cube × trigger_multiplier)   -- 0 on perfect sweep
///       + PERFECT_BONUS                          -- only on perfect sweep
/// ```
///
/// Each cube count that completes the full measurement window without any
/// vblank signal contributes a flat `POINTS_PER_CLEAN_CUBE`.  When a trigger
/// fires, the cube count at which it fired is multiplied by a severity-
/// dependent factor: a freeze scores higher than red because it is one event,
/// not a regime of consistent delivery failure.
///
/// A perfect sweep, no trigger across all tested cube counts, receives a
/// flat `PERFECT_BONUS` on top of the clean-pass points, rewarding hardware
/// that never loses vblank sync regardless of cube count.
///
/// # Comparability
///
/// Scores are only comparable between runs using the **same shader variant**
/// (high-end vs low-end), the same `--bench-secs`, and the same `--bench-max`.
/// The startup banner and the score footer both print the active shader so
/// mixed comparisons cannot happen silently.
#[derive(Debug, Clone)]
pub struct BenchScore {
    /// Total composite score.
    pub total: u32,
    /// Points contributed by clean-pass cube counts.
    pub clean_points: u32,
    /// Penalty attributed to the trigger event (0 on a perfect sweep).
    pub trigger_points: u32,
    /// Flat bonus awarded only when the sweep completes without any trigger.
    pub perfect_bonus: u32,
    /// Number of cube counts that completed cleanly.
    pub clean_cubes: u32,
    /// Cube count and trigger type where the sweep ended, if any.
    pub trigger: Option<(u32, BenchTrigger)>,
}

/// Points per cube count that passed the full measurement window cleanly.
const POINTS_PER_CLEAN_CUBE: u32 = 100;
/// Multiplier on the trigger cube count for a visible freeze.
const FREEZE_TRIGGER_MULTIPLIER: u32 = 40;
/// Multiplier on the trigger cube count for a red (lasting stutter).
const RED_TRIGGER_MULTIPLIER: u32 = 10;
/// Multiplier on the trigger cube count for a sync failure (`--bench-sync`).
const SYNC_TRIGGER_MULTIPLIER: u32 = 40;
/// Flat bonus awarded when the entire sweep completes with no trigger at all.
const PERFECT_BONUS: u32 = 500;

impl BenchScore {
    /// Computes the score from the completed result set.
    ///
    /// `results` must be the final slice from [`BenchmarkState`], the last
    /// entry may or may not carry a trigger.
    pub(crate) fn compute(results: &[BenchStepResult]) -> Self {
        let clean_cubes = results.iter().take_while(|r| r.trigger.is_none()).count() as u32;
        let clean_points = clean_cubes * POINTS_PER_CLEAN_CUBE;

        let trigger_entry = results.iter().find(|r| r.trigger.is_some());

        let (trigger_points, perfect_bonus, trigger) = match trigger_entry {
            None => (0, PERFECT_BONUS, None),
            Some(r) => {
                let t = r.trigger.unwrap();
                let mult = match t {
                    BenchTrigger::Freeze => FREEZE_TRIGGER_MULTIPLIER,
                    BenchTrigger::Red => RED_TRIGGER_MULTIPLIER,
                    BenchTrigger::Sync => SYNC_TRIGGER_MULTIPLIER,
                };
                let penalty = r.cube_count * mult;
                (penalty.min(clean_points), 0, Some((r.cube_count, t)))
            }
        };

        let total = clean_points + perfect_bonus;

        Self {
            total,
            clean_points,
            trigger_points,
            perfect_bonus,
            clean_cubes,
            trigger,
        }
    }

    /// Returns a short letter grade that maps score ranges to an intuitive
    /// tier label, useful for quick cross-machine comparisons.
    fn grade(&self, bench_max: u32) -> &'static str {
        let norm = if bench_max == 0 {
            0.0
        } else {
            self.total as f32 / ((bench_max * POINTS_PER_CLEAN_CUBE) as f32 + PERFECT_BONUS as f32)
        };
        match norm {
            n if n >= 0.95 => "S",
            n if n >= 0.75 => "A",
            n if n >= 0.50 => "B",
            n if n >= 0.25 => "C",
            _ => "D",
        }
    }
}

/// Phase of a single benchmark step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StepPhase {
    /// Still in the warmup window, signals are ignored.
    Warmup,
    /// Warmup has elapsed, but the settle window has not, signals are ignored.
    Settling,
    /// Settle window elapsed, signals now count.
    Measuring,
    /// `--bench-step`: cubes come in one by one, signals count here too.
    Climbing,
}

/// Drives the benchmark state machine across a cube-count sweep.
///
/// Each step tests a single cube count for `step_secs` seconds total, of which
/// the first `warmup_secs` are discarded, followed by a settle window during
/// which signals are collected but not acted on. This gives the compositor
/// time to recover from the warmup transition and the EMA time to converge
/// before any trigger can fire.
///
/// The settle window defaults to [`SETTLE_SECS_DEFAULT`] but is shortened
/// automatically when the configured step is too short to accommodate it, down
/// to [`SETTLE_SECS_MIN`]. When even the minimum settle window leaves no room
/// for a measurement, [`BenchmarkState::new`] panics with a clear message
/// rather than silently producing a run with zero evaluable frames.
///
/// Advancing past `max_cubes` or receiving a terminal trigger both cause
/// [`BenchmarkState::is_done`] to return `true`, at which point the caller
/// should close the window and call [`BenchmarkState::print_report`].
pub struct BenchmarkState {
    /// Seconds allotted to each step (including warmup and settle window).
    step_secs: u64,
    /// Seconds to discard at the start of each step.
    warmup_secs: u64,
    /// Effective settle window for this run, in seconds. Computed in
    /// [`BenchmarkState::new`] from the step and warmup durations so the
    /// remaining measurement time is always at least
    /// [`MIN_MEASURED_SECS`].
    settle_secs: f32,
    /// First cube count to probe.
    start_cubes: u32,
    /// Cubes added after each step.
    step_cubes: u32,
    /// Cube count the current climb started from.
    climb_from: u32,
    /// Highest cube count to probe before declaring a clean pass.
    max_cubes: u32,

    /// Current cube count under test.
    pub current_cubes: u32,
    /// Wall-clock anchor for the current step (set when the step starts).
    step_start: Instant,
    /// Wall-clock anchor for the start of the settle window within a step.
    measure_start: Option<Instant>,
    phase: StepPhase,

    /// Since when red has been lit without a break, in the measurement window.
    red_since: Option<Instant>,

    /// `--bench-sync`: a step fails when its mean sync score is below this (0-100).
    sync_threshold: Option<f32>,
    /// Sync scores seen while measuring the current step: sum, minimum and count.
    sync_sum: f64,
    sync_min: f32,
    sync_frames: u32,
    /// Room time: seconds at the start of the measurement window that the sync gate ignores,
    /// and that are added to every step so the gate still sees the full window.
    sync_room_secs: f32,
    /// When the current step entered the measurement window.
    measuring_since: Option<Instant>,

    /// Accumulated results, one per completed step.
    results: Vec<BenchStepResult>,
    /// Set once we have a terminal result (trigger fired or sweep complete).
    done: bool,
}

/// Minimum measurement-window duration, in seconds, required before a clean
/// pass is credited. Below this the step has essentially no samples and is
/// recorded as inconclusive (no trigger, no clean credit).
const MIN_MEASURED_SECS: f32 = 0.5;

/// Default settle-window duration at the start of the measurement phase.
///
/// The compositor is still settling after the warmup transition and the EMA
/// has not yet converged from its 1.0 seed, so a single early-window hiccup
/// would otherwise end the step before any real signal exists. This is the
/// value used when the configured step is long enough to afford it.
const SETTLE_SECS_DEFAULT: f32 = 1.0;

/// Minimum settle-window duration. Used when the configured step is too short
/// to afford the default, below this the EMA cannot converge and the filter
/// stops doing useful work, so the run is aborted instead.
const SETTLE_SECS_MIN: f32 = 0.25;

/// Time between two cubes on the way to the next step.
const CLIMB_SECS: f32 = 0.1;

/// How long red must stay lit to end a step. In seconds, not frames, so it means the same
/// to the player at any refresh rate.
const RED_HOLD_SECS: f32 = 1.0;

/// A single frame on screen this much longer than usual is a freeze the player sees. Compared
/// with the frames before it, so a low but even frame rate is not a freeze.
const FREEZE_MS: f32 = 100.0;

impl BenchmarkState {
    /// Creates a new benchmark starting at 1 cube.
    ///
    /// Computes the effective settle window from the step and warmup durations
    /// so the measurement phase always has at least [`MIN_MEASURED_SECS`] of
    /// evaluable frames. Shortens the settle window down to
    /// [`SETTLE_SECS_MIN`] when necessary, panics only when even that leaves
    /// no room for measurement.
    ///
    /// # Panics
    /// Panics if `warmup_secs >= step_secs`, or if the step is too short to
    /// accommodate the minimum settle window plus [`MIN_MEASURED_SECS`].
    pub fn new(step_secs: u64, warmup_secs: u64, max_cubes: u32) -> Self {
        assert!(
            warmup_secs < step_secs,
            "--bench-warmup ({warmup_secs}s) must be less than --bench-secs ({step_secs}s)"
        );

        // Available time for settle + measure, after warmup.
        let post_warmup_secs = (step_secs - warmup_secs) as f32;

        // The smallest post-warmup budget that still allows a meaningful run:
        // minimum settle + minimum measurement.
        let min_required = SETTLE_SECS_MIN + MIN_MEASURED_SECS;
        assert!(
            post_warmup_secs >= min_required,
            "--bench-secs ({step_secs}s) minus --bench-warmup ({warmup_secs}s) = \
             {post_warmup_secs:.2}s, which is less than the {min_required:.2}s required \
             for the minimum settle ({SETTLE_SECS_MIN:.2}s) plus minimum measurement \
             ({MIN_MEASURED_SECS:.2}s) windows. Increase --bench-secs or decrease \
             --bench-warmup."
        );

        // Prefer the full default settle window, shrink it as needed so the
        // remaining measurement time is at least MIN_MEASURED_SECS.
        let settle_secs =
            SETTLE_SECS_DEFAULT.min((post_warmup_secs - MIN_MEASURED_SECS).max(SETTLE_SECS_MIN));

        let now = Instant::now();
        eprintln!(
            "\n[BENCH] Starting sweep: up to {max_cubes} cubes, {step_secs}s/step, \
             {warmup_secs}s warmup, {settle_secs:.2}s settle"
        );
        Self {
            step_secs,
            warmup_secs,
            settle_secs,
            start_cubes: 1,
            step_cubes: 1,
            climb_from: 1,
            max_cubes,
            current_cubes: 1,
            step_start: now,
            measure_start: None,
            phase: StepPhase::Warmup,
            red_since: None,
            sync_threshold: None,
            sync_sum: 0.0,
            sync_min: f32::MAX,
            sync_frames: 0,
            sync_room_secs: 0.0,
            measuring_since: None,
            results: Vec::new(),
            done: false,
        }
    }

    /// Starts the sweep at `cubes` instead of 1.
    pub fn with_start(mut self, cubes: u32) -> Self {
        self.start_cubes = cubes;
        self.current_cubes = cubes;
        if cubes > 1 {
            eprintln!("[BENCH] starting at {cubes} cubes");
        }
        self
    }

    /// Adds `cubes` after each step instead of 1. They come in one by one, so the GPU load
    /// keeps changing, and stutter on the way counts.
    pub fn with_step(mut self, cubes: u32) -> Self {
        self.step_cubes = cubes;
        if cubes > 1 {
            eprintln!("[BENCH] adding {cubes} cubes each step, one every {CLIMB_SECS}s");
        }
        self
    }

    /// Fails any step whose mean sync score over the measurement window is below `threshold`
    /// (0-100). With 90, a mean of 89.9 fails and 90.0 passes. `None` leaves it off.
    pub fn with_sync_threshold(mut self, threshold: Option<f32>) -> Self {
        self.sync_threshold = threshold;
        if let Some(t) = threshold {
            eprintln!("[BENCH] sync gate: a step needs a mean sync score of at least {t:.1}");
        }
        self
    }

    /// Room time for the sync gate, like `--bench-warmup` is for the other triggers: the first
    /// `secs` seconds of the measurement window are not scored, and each step runs `secs`
    /// longer so the gate still has the whole window. Only used with a sync threshold.
    pub fn with_sync_room(mut self, secs: f32) -> Self {
        self.sync_room_secs = secs.max(0.0);
        if self.sync_threshold.is_some() && self.sync_room_secs > 0.0 {
            eprintln!(
                "[BENCH] sync room: {:.2}s per step, not scored (steps run that much longer)",
                self.sync_room_secs
            );
        }
        self
    }

    /// Feeds one frame's sync score (0-100). Only counts in the measurement window, after the
    /// sync room time.
    pub fn observe_sync(&mut self, sync_score: f32) {
        if self.phase != StepPhase::Measuring {
            return;
        }
        let room_over = self
            .measuring_since
            .map_or(true, |t| t.elapsed().as_secs_f32() >= self.sync_room_secs);
        if !room_over {
            return;
        }
        self.sync_sum += sync_score as f64;
        self.sync_min = self.sync_min.min(sync_score);
        self.sync_frames = self.sync_frames.saturating_add(1);
    }

    fn reset_sync_stats(&mut self) {
        self.sync_sum = 0.0;
        self.sync_min = f32::MAX;
        self.sync_frames = 0;
    }

    /// Whether the step that just ended fails the sync gate. Prints the numbers either way.
    fn sync_failed(&self) -> bool {
        let Some(threshold) = self.sync_threshold else {
            return false;
        };
        if self.sync_frames == 0 {
            eprintln!(
                "[BENCH] {} cubes - no sync samples (no hardware presentation timestamps?), \
                 failing the sync gate",
                self.current_cubes
            );
            return true;
        }
        let mean = (self.sync_sum / self.sync_frames as f64) as f32;
        eprintln!(
            "[BENCH] {} cubes - sync mean {:.2}, min {:.2} over {} frames (gate {:.1})",
            self.current_cubes, mean, self.sync_min, self.sync_frames, threshold
        );
        mean < threshold
    }

    /// Called every rendered frame. `red` says whether the red marker is lit.
    /// `extra_ms` is how much longer than usual a frame stayed on screen, the worst one since
    /// the last call.
    ///
    /// A step ends only on what a player notices: red lit for [`RED_HOLD_SECS`], or one freeze
    /// of [`FREEZE_MS`]. Yellow is a marker on screen and never ends a step.
    ///
    /// Returns `true` when the benchmark has just transitioned to done, so the
    /// caller knows to request an event-loop exit after this frame.
    pub fn tick(&mut self, red: bool, extra_ms: f32) -> bool {
        if self.done {
            return false;
        }

        let now = Instant::now();
        let step_elapsed = now.duration_since(self.step_start).as_secs_f64();

        // ── Warmup → Settling transition ───────────────────────────────────
        if self.phase == StepPhase::Warmup && step_elapsed >= self.warmup_secs as f64 {
            self.phase = StepPhase::Settling;
            self.measure_start = Some(now);
            eprintln!(
                "[BENCH] {} cubes - warmup done, settling {:.2}s…",
                self.current_cubes, self.settle_secs
            );
        }

        // ── Settling → Measuring transition ────────────────────────────────
        if self.phase == StepPhase::Settling {
            let settle_elapsed = self
                .measure_start
                .map(|t| now.duration_since(t).as_secs_f32())
                .unwrap_or(0.0);
            if settle_elapsed >= self.settle_secs {
                self.phase = StepPhase::Measuring;
                self.red_since = None;
                self.reset_sync_stats();
                self.measuring_since = Some(now);
                eprintln!("[BENCH] {} cubes - settled, measuring…", self.current_cubes);
            }
        }

        // ── Signal detection (climb and measurement window only) ───────────
        if self.phase == StepPhase::Climbing || self.phase == StepPhase::Measuring {
            let measured_secs = now
                .duration_since(self.measure_start.unwrap())
                .as_secs_f32();

            if red {
                self.red_since.get_or_insert(now);
            } else {
                self.red_since = None;
            }
            let red_secs = self
                .red_since
                .map_or(0.0, |t| now.duration_since(t).as_secs_f32());

            let trigger = if extra_ms >= FREEZE_MS {
                eprintln!(
                    "[BENCH] {} cubes - the picture froze {extra_ms:.0}ms longer than usual, ending step",
                    self.current_cubes
                );
                Some(BenchTrigger::Freeze)
            } else if red_secs >= RED_HOLD_SECS {
                eprintln!(
                    "[BENCH] {} cubes - red for {red_secs:.1}s, ending step",
                    self.current_cubes
                );
                Some(BenchTrigger::Red)
            } else {
                None
            };
            if trigger.is_some() {
                self.record_step(measured_secs, trigger);
                self.done = true;
                return true;
            }

            if self.phase == StepPhase::Climbing {
                let climbed = (measured_secs / CLIMB_SECS) as u32;
                let target = self.climb_from + self.step_cubes;
                self.current_cubes = (self.climb_from + climbed).min(target);
                if self.current_cubes == target {
                    // The climb was the warmup, only the measurement window is left.
                    self.phase = StepPhase::Measuring;
                    self.step_start = now
                        - Duration::from_secs_f32(self.warmup_secs as f32 + self.settle_secs);
                    self.measure_start = Some(now);
                    self.measuring_since = Some(now);
                    eprintln!("[BENCH] {target} cubes - reached, measuring…");
                }
                return false;
            }

            // Step timer expired, clean pass for this cube count. With a sync gate the step
            // runs `sync_room_secs` longer, the room time before the sync frames count.
            let step_len = self.step_secs as f64
                + if self.sync_threshold.is_some() {
                    self.sync_room_secs as f64
                } else {
                    0.0
                };
            // While red is lit the step goes on until it is clear whether it lasts.
            if step_elapsed >= step_len && self.red_since.is_none() {
                if measured_secs < MIN_MEASURED_SECS {
                    eprintln!(
                        "[BENCH] {} cubes - inconclusive (only {:.2}s measured, minimum {:.2}s)",
                        self.current_cubes, measured_secs, MIN_MEASURED_SECS
                    );
                } else {
                    let failed = self.sync_failed();
                    self.record_step(measured_secs, failed.then_some(BenchTrigger::Sync));
                    if failed {
                        self.done = true;
                        return true;
                    }
                }

                if self.current_cubes.saturating_add(self.step_cubes) > self.max_cubes {
                    // Entire sweep completed without a trigger.
                    self.done = true;
                    return true;
                }

                self.advance_step(now);
            }
        }

        false
    }

    /// Advances to the next cube count, resetting all per-step state.
    fn advance_step(&mut self, now: Instant) {
        if self.step_cubes > 1 {
            self.climb_from = self.current_cubes;
            self.phase = StepPhase::Climbing;
            self.measure_start = Some(now);
            self.red_since = None;
            self.reset_sync_stats();
            eprintln!(
                "[BENCH] Climbing to {} cubes…",
                self.climb_from + self.step_cubes
            );
            return;
        }
        self.current_cubes += 1;
        self.step_start = now;
        self.measure_start = None;
        self.phase = StepPhase::Warmup;
        self.red_since = None;
        self.reset_sync_stats();
        self.measuring_since = None;
        eprintln!(
            "[BENCH] Advancing to {} cubes (warmup {}s)…",
            self.current_cubes, self.warmup_secs
        );
    }

    fn record_step(&mut self, measured_secs: f32, trigger: Option<BenchTrigger>) {
        let label = match trigger {
            None => "PASS".to_owned(),
            Some(BenchTrigger::Freeze) => "FREEZE (visible)".to_owned(),
            Some(BenchTrigger::Red) => "RED    (lasting stutter)".to_owned(),
            Some(BenchTrigger::Sync) => "SYNC   (mean sync below the gate)".to_owned(),
        };
        eprintln!(
            "[BENCH] {} cubes → {label}  ({measured_secs:.1}s measured)",
            self.current_cubes
        );
        self.results.push(BenchStepResult {
            cube_count: self.current_cubes,
            measured_secs,
            trigger,
        });
    }

    /// Returns `true` when the current step is in the measurement window.
    ///
    /// During warmup and settling this returns `false`, transitions to `true`
    /// once both periods elapse.  The renderer uses this to freeze animation
    /// (`speed = 0`) on the low-end shader so OBB early-exit variance is
    /// eliminated from the benchmark signal.
    #[inline]
    pub fn is_measuring(&self) -> bool {
        matches!(self.phase, StepPhase::Measuring | StepPhase::Climbing)
    }

    /// Whether the cube count changes while stutter is being judged.
    pub fn climbs(&self) -> bool {
        self.step_cubes > 1
    }

    /// Prints the final human-readable benchmark report to stdout.
    ///
    /// Should be called after [`BenchmarkState::is_done`] returns `true`,
    /// typically just before the event loop exits.
    pub fn print_report(&self) {
        println!("\n══════════════════════════════════════════");
        println!("  COMPOSITOR BENCHMARK RESULTS");
        println!("══════════════════════════════════════════");

        let clean: Vec<_> = self
            .results
            .iter()
            .filter(|r| r.trigger.is_none())
            .collect();

        let trigger_step = self.results.iter().find(|r| r.trigger.is_some());

        if clean.is_empty() && trigger_step.is_none() {
            println!("  No steps completed.");
            return;
        }

        if !clean.is_empty() {
            let max_clean = clean.last().unwrap().cube_count;
            println!("  ✓  Clean up to   : {max_clean} cubes");
            println!("  Steps passed     :");
            for r in &clean {
                println!(
                    "       {} cubes - PASS ({:.1}s measured)",
                    r.cube_count, r.measured_secs
                );
            }
        }

        match trigger_step {
            None => {
                println!("\n  ✓  Entire sweep completed with NO compositor pressure detected.");
                println!(
                    "     The compositor handled up to {} cubes cleanly.",
                    self.results.last().map_or(0, |r| r.cube_count)
                );
            }
            Some(r) => {
                let signal = match r.trigger.unwrap() {
                    BenchTrigger::Freeze => "FREEZE - one freeze long enough to see",
                    BenchTrigger::Red => "RED    - stutter that lasted (red diamond)",
                    BenchTrigger::Sync => "SYNC   - mean sync below the --bench-sync gate",
                };
                println!("\n  ✗  Trigger at     : {} cubes", r.cube_count);
                println!("     Signal         : {signal}");
                println!(
                    "     Measured for   : {:.1}s before trigger",
                    r.measured_secs
                );

                let safe_count = clean.last().map_or(0, |c| c.cube_count);
                if self.start_cubes > 1 && r.cube_count == self.start_cubes {
                    println!("\n  ⚠  Failed at the first count tested, use a lower --bench-start.");
                } else if safe_count == 0 {
                    println!("\n  ⚠  Compositor could not sustain even 1 cube without pressure.");
                } else {
                    println!("\n  ➜  Maximum safe cube count: {safe_count}");
                }
            }
        }

        // ── Score ─────────────────────────────────────────────────────────
        if self.start_cubes > 1 || self.step_cubes > 1 {
            println!("\n  No score: the sweep did not test every cube count from 1.");
            println!("══════════════════════════════════════════\n");
            return;
        }
        let score = BenchScore::compute(&self.results);
        println!("\n──────────────────────────────────────────");
        println!("  SCORE");
        println!("──────────────────────────────────────────");
        println!("  Grade          : {}", score.grade(self.max_cubes));
        println!("  Total          : {}", score.total);
        println!(
            "  Clean passes   : {} cubes × {} pts = {}",
            score.clean_cubes, POINTS_PER_CLEAN_CUBE, score.clean_points
        );

        match score.trigger {
            None => {
                println!("  Perfect bonus  : +{}", score.perfect_bonus);
            }
            Some((cube, BenchTrigger::Freeze)) => {
                println!(
                    "  Freeze trigger : {} cubes (penalty {} pts, capped)",
                    cube, score.trigger_points
                );
            }
            Some((cube, BenchTrigger::Red)) => {
                println!(
                    "  Red trigger    : {} cubes (penalty {} pts, capped)",
                    cube, score.trigger_points
                );
            }
            Some((cube, BenchTrigger::Sync)) => {
                println!(
                    "  Sync trigger   : {} cubes (penalty {} pts, capped)",
                    cube, score.trigger_points
                );
            }
        }

        println!("──────────────────────────────────────────");
        println!("  NOTE: scores are comparable only between");
        println!("  runs with the same shader, --bench-secs,");
        println!("  and --bench-max values.");
        println!("══════════════════════════════════════════\n");
    }
}
