use std::time::{Duration, Instant};

use gpui_kit::{ScrollDelta, ScrollEvent, TouchPhase};

const WHEEL_ROWS_PER_NOTCH: f32 = 3.0;
/// On Windows it is the person's own setting, and 3 unless they change it.
pub(super) const LINES_PER_NOTCH: f32 = if cfg!(target_os = "macos") { 1.0 } else { 3.0 };
const WHEEL_STREAK_WINDOW: Duration = Duration::from_millis(260);
const PIXEL_STREAM_WINDOW: Duration = Duration::from_millis(180);
const PIXEL_BOOST_THRESHOLD_PX_S: f32 = 650.0;
const PIXEL_BOOST_FULL_PX_S: f32 = 2_850.0;
const MIN_BOOST_PAGES: f32 = 3.0;
const MAX_DEPTH_SCALE: f32 = 14.0;
const MIN_COAST_VELOCITY_PX_S: f32 = 24.0;
const MAX_COAST_VELOCITY_PX_S: f32 = 28_000.0;
const MAX_FRAME_DT_SECS: f32 = 0.032;

#[derive(Clone, Copy, Debug)]
pub(super) struct ScrollMetrics {
    pub(super) row_height: f32,
    pub(super) line_height: f32,
    pub(super) lines_per_notch: f32,
    pub(super) viewport_height: f32,
    pub(super) max_scroll: f32,
}

impl ScrollMetrics {
    fn pages(self) -> f32 {
        if self.viewport_height <= 1.0 || self.max_scroll <= 0.0 {
            1.0
        } else {
            (self.max_scroll / self.viewport_height).max(1.0)
        }
    }

    fn depth_scale(self) -> f32 {
        let pages = self.pages();
        if pages <= MIN_BOOST_PAGES {
            1.0
        } else {
            (1.0 + (pages / MIN_BOOST_PAGES).ln() * 1.45).min(MAX_DEPTH_SCALE)
        }
    }

    fn coast_tau(self) -> f32 {
        let pages = self.pages();
        if pages <= MIN_BOOST_PAGES {
            0.16
        } else {
            (0.20 + (pages / MIN_BOOST_PAGES).ln() * 0.032).min(0.40)
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct ScrollOutcome {
    pub(super) extra_y: f32,
    pub(super) start_coast: bool,
}

#[derive(Debug, Default)]
pub(super) struct TreeScrollPhysics {
    last_wheel_at: Option<Instant>,
    wheel_dir: f32,
    wheel_streak: f32,
    last_pixel_at: Option<Instant>,
    pixel_dir: f32,
    pixel_ema_speed: f32,
    coast_velocity: f32,
    coast_tau: f32,
    last_coast_frame: Option<Instant>,
    coast_scheduled: bool,
}

impl TreeScrollPhysics {
    pub(super) fn stop_coast(&mut self) {
        self.coast_velocity = 0.0;
        self.last_coast_frame = None;
        self.coast_scheduled = false;
    }

    pub(super) fn mark_coast_scheduled(&mut self) {
        self.coast_scheduled = true;
    }

    pub(super) fn on_scroll(
        &mut self,
        event: &ScrollEvent,
        metrics: ScrollMetrics,
        now: Instant,
    ) -> ScrollOutcome {
        if metrics.max_scroll <= 0.0 {
            self.stop_coast();
            return ScrollOutcome::default();
        }
        match event.delta {
            ScrollDelta::Lines(delta) => {
                if delta.y.abs() <= f32::EPSILON || delta.x.abs() > delta.y.abs() {
                    return ScrollOutcome::default();
                }
                self.on_wheel_lines(delta.y, metrics, now)
            }
            ScrollDelta::Pixels(delta) => {
                let (dx, dy) = (delta.x.as_f32(), delta.y.as_f32());
                if dy.abs() <= f32::EPSILON || dx.abs() > dy.abs() {
                    return ScrollOutcome::default();
                }
                self.on_pixel_scroll(dy, event.touch_phase, metrics, now)
            }
        }
    }

    fn on_wheel_lines(
        &mut self,
        lines_y: f32,
        metrics: ScrollMetrics,
        now: Instant,
    ) -> ScrollOutcome {
        self.last_pixel_at = None;
        self.pixel_ema_speed = 0.0;

        let dir = lines_y.signum();
        let continuous = self
            .last_wheel_at
            .is_some_and(|prev| now.saturating_duration_since(prev) <= WHEEL_STREAK_WINDOW)
            && (self.wheel_dir - dir).abs() < 0.5;
        if continuous {
            let dt = self.last_wheel_at.map_or(0.08, |prev| {
                now.saturating_duration_since(prev).as_secs_f32()
            });
            let cadence_gain = (0.14 / dt.clamp(0.025, 0.26)).clamp(0.18, 0.45);
            self.wheel_streak = (self.wheel_streak + cadence_gain).min(1.0);
        } else {
            self.wheel_streak = 0.0;
            self.coast_velocity = 0.0;
            self.last_coast_frame = None;
        }
        self.last_wheel_at = Some(now);
        self.wheel_dir = dir;

        let notches = lines_y.abs() / metrics.lines_per_notch.max(1.0);
        let effective_notches = if notches < 1.0 {
            dir * notches.powf(0.55)
        } else {
            dir * notches
        };
        let depth = metrics.depth_scale();
        let accel = 1.0 + self.wheel_streak * self.wheel_streak * (depth - 1.0);
        let base_step = metrics.row_height.max(16.0) * WHEEL_ROWS_PER_NOTCH;
        let target_y = effective_notches * base_step * accel;
        let gpui_base_y = lines_y * metrics.line_height.max(1.0);
        let extra_y = target_y - gpui_base_y;

        let throw_gain = 2.0 + self.wheel_streak * (2.6 + depth * 0.45);
        let impulse = target_y * throw_gain;
        let combined = if self.coast_velocity * dir > 1.0 {
            self.coast_velocity * 0.55 + impulse
        } else {
            impulse
        };
        self.coast_velocity = combined.clamp(-MAX_COAST_VELOCITY_PX_S, MAX_COAST_VELOCITY_PX_S);
        self.coast_tau = metrics.coast_tau();
        self.last_coast_frame = Some(now);

        let start_coast =
            !self.coast_scheduled && self.coast_velocity.abs() >= MIN_COAST_VELOCITY_PX_S;
        ScrollOutcome {
            extra_y,
            start_coast,
        }
    }

    fn on_pixel_scroll(
        &mut self,
        dy: f32,
        phase: TouchPhase,
        metrics: ScrollMetrics,
        now: Instant,
    ) -> ScrollOutcome {
        self.stop_coast();
        self.last_wheel_at = None;
        self.wheel_streak = 0.0;

        let dir = dy.signum();
        if phase == TouchPhase::Started {
            self.last_pixel_at = Some(now);
            self.pixel_dir = dir;
            self.pixel_ema_speed = 0.0;
            return ScrollOutcome::default();
        }
        let prev = self.last_pixel_at.replace(now);
        let Some(prev) = prev else {
            self.pixel_dir = dir;
            self.pixel_ema_speed = 0.0;
            return ScrollOutcome::default();
        };
        let elapsed = now.saturating_duration_since(prev);
        if elapsed > PIXEL_STREAM_WINDOW || (self.pixel_dir - dir).abs() >= 0.5 {
            self.pixel_dir = dir;
            self.pixel_ema_speed = 0.0;
            return ScrollOutcome::default();
        }

        let dt = elapsed.as_secs_f32().max(0.004);
        let speed = dy.abs() / dt;
        self.pixel_ema_speed = if self.pixel_ema_speed <= 0.0 {
            speed
        } else {
            self.pixel_ema_speed * 0.65 + speed * 0.35
        };

        let depth = metrics.depth_scale();
        if depth <= 1.0 || self.pixel_ema_speed <= PIXEL_BOOST_THRESHOLD_PX_S {
            return ScrollOutcome::default();
        }
        let span = (PIXEL_BOOST_FULL_PX_S - PIXEL_BOOST_THRESHOLD_PX_S).max(1.0);
        let ramp = ((self.pixel_ema_speed - PIXEL_BOOST_THRESHOLD_PX_S) / span).clamp(0.0, 1.0);
        let mult = 1.0 + ramp * ramp * (depth - 1.0);
        ScrollOutcome {
            extra_y: dy * (mult - 1.0),
            start_coast: false,
        }
    }

    pub(super) fn step_coast(&mut self, now: Instant) -> Option<f32> {
        self.coast_scheduled = false;
        if self.coast_velocity.abs() < MIN_COAST_VELOCITY_PX_S {
            self.stop_coast();
            return None;
        }
        let dt = self
            .last_coast_frame
            .map_or(0.016, |prev| {
                now.saturating_duration_since(prev).as_secs_f32()
            })
            .clamp(0.001, MAX_FRAME_DT_SECS);
        self.last_coast_frame = Some(now);
        let delta = self.coast_velocity * dt;
        let tau = self.coast_tau.max(0.08);
        self.coast_velocity *= (-dt / tau).exp();
        if self.coast_velocity.abs() < MIN_COAST_VELOCITY_PX_S {
            self.coast_velocity = 0.0;
            self.last_coast_frame = None;
        }
        Some(delta)
    }

    pub(super) fn has_coast(&self) -> bool {
        self.coast_velocity.abs() >= MIN_COAST_VELOCITY_PX_S
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use gpui_kit::{Modifiers, ScrollDelta, ScrollEvent, ScrollSource, TouchPhase, point, px};

    use super::{ScrollMetrics, TreeScrollPhysics};

    fn metrics(rows: usize) -> ScrollMetrics {
        let row_height = 28.0;
        let viewport_height = 600.0;
        #[expect(
            clippy::cast_precision_loss,
            reason = "test fixture row counts fit accurately in f32"
        )]
        let max_scroll = (rows as f32 * row_height - viewport_height).max(0.0);
        ScrollMetrics {
            row_height,
            line_height: 20.0,
            lines_per_notch: 1.0,
            viewport_height,
            max_scroll,
        }
    }

    fn wheel(lines: f32) -> ScrollEvent {
        ScrollEvent {
            position: point(px(100.), px(100.)),
            delta: ScrollDelta::Lines(point(0.0, lines)),
            modifiers: Modifiers::default(),
            touch_phase: TouchPhase::Moved,
            source: ScrollSource::default(),
        }
    }

    fn pixels(dy: f32, phase: TouchPhase) -> ScrollEvent {
        ScrollEvent {
            position: point(px(100.), px(100.)),
            delta: ScrollDelta::Pixels(point(px(0.), px(dy))),
            modifiers: Modifiers::default(),
            touch_phase: phase,
            source: ScrollSource::default(),
        }
    }

    #[test]
    fn mouse_wheel_boosts_base_step_and_accelerates_further_on_large_folders() {
        let now = Instant::now();
        let small = metrics(50);
        let huge = metrics(10_000);

        let mut p_small = TreeScrollPhysics::default();
        let mut p_huge = TreeScrollPhysics::default();
        let mut small_total = 0.0_f32;
        let mut huge_total = 0.0_f32;
        for step in 0..6_u64 {
            let t = now + Duration::from_millis(step * 45);
            let out_s = p_small.on_scroll(&wheel(-1.0), small, t);
            let out_h = p_huge.on_scroll(&wheel(-1.0), huge, t);
            small_total += -20.0 + out_s.extra_y;
            huge_total += -20.0 + out_h.extra_y;
            assert!(out_h.start_coast || p_huge.has_coast());
        }
        assert!(small_total < -400.0, "got {small_total}");
        assert!(
            huge_total < small_total * 2.5,
            "huge={huge_total} vs small={small_total}"
        );

        let mut coast_dist = 0.0_f32;
        let mut frame_t = now + Duration::from_millis(6 * 45);
        for _ in 0..240 {
            frame_t += Duration::from_millis(16);
            let Some(dy) = p_huge.step_coast(frame_t) else {
                break;
            };
            coast_dist += dy;
        }
        assert!(
            coast_dist < -1_500.0,
            "expected long throw, got {coast_dist}"
        );
        assert!(!p_huge.has_coast());
    }

    #[test]
    fn a_wheel_notch_moves_as_far_whatever_lines_the_platform_gives_it() {
        let now = Instant::now();
        let travel = |lines_per_notch: f32| {
            let list = ScrollMetrics {
                lines_per_notch,
                ..metrics(10_000)
            };
            let mut physics = TreeScrollPhysics::default();
            let mut moved = 0.0_f32;
            for step in 0..6_u64 {
                let t = now + Duration::from_millis(step * 45);
                let out = physics.on_scroll(&wheel(-lines_per_notch), list, t);
                moved += out.extra_y - lines_per_notch * list.line_height;
            }
            (moved, physics.coast_velocity)
        };
        let (one, three) = (travel(1.0), travel(3.0));
        assert!((one.0 - three.0).abs() < 0.5, "{one:?} against {three:?}");
        assert!((one.1 - three.1).abs() < 0.5, "{one:?} against {three:?}");
    }

    #[test]
    fn isolated_or_gentle_pixel_scrolls_stay_exact_while_fast_flicks_accelerate_on_large_lists() {
        let now = Instant::now();
        let huge = metrics(10_000);

        let mut isolated = TreeScrollPhysics::default();
        let first = isolated.on_scroll(&pixels(-290.0, TouchPhase::Moved), huge, now);
        assert_eq!(first.extra_y, 0.0);
        assert!(!first.start_coast);

        let mut gentle = TreeScrollPhysics::default();
        for step in 0..5_u64 {
            let t = now + Duration::from_millis(step * 16);
            let out = gentle.on_scroll(&pixels(-6.0, TouchPhase::Moved), huge, t);
            assert_eq!(out.extra_y, 0.0);
        }

        let mut fast = TreeScrollPhysics::default();
        let mut extra_total = 0.0_f32;
        for step in 0..8_u64 {
            let t = now + Duration::from_millis(step * 16);
            let out = fast.on_scroll(&pixels(-60.0, TouchPhase::Moved), huge, t);
            extra_total += out.extra_y;
        }
        assert!(
            extra_total < -1_200.0,
            "expected boosted flick, got {extra_total}"
        );
    }

    #[test]
    fn reversing_direction_immediately_cancels_coast_and_resets_streak() {
        let now = Instant::now();
        let huge = metrics(5_000);
        let mut physics = TreeScrollPhysics::default();
        for step in 0..5_u64 {
            let t = now + Duration::from_millis(step * 40);
            physics.on_scroll(&wheel(-1.0), huge, t);
        }
        assert!(physics.has_coast());

        let reverse = physics.on_scroll(&wheel(1.0), huge, now + Duration::from_millis(5 * 40));
        assert!(reverse.extra_y > 0.0);
        assert!(
            physics
                .step_coast(now + Duration::from_millis(5 * 40 + 16))
                .unwrap()
                > 0.0
        );
    }
}
