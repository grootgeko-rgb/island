//! Animation primitives.
//!
//! One spring type, integrated with a fixed substep so a dropped frame or a
//! 1 Hz timer tick cannot make the animation explode. Anything the island
//! moves — the pill growing into the bar, artwork corner radius, lyric line
//! entry, opacity ramps — is an `Animated` driven by one of these.

/// Critically-damped-ish spring parameters. `damping = 2 * sqrt(stiffness)`
/// is exactly critical; slightly under gives the small overshoot that makes a
/// morph feel alive, slightly over makes fades land without a bounce.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spring {
    pub stiffness: f32,
    pub damping: f32,
}

impl Spring {
    pub fn new(stiffness: f32, damping: f32) -> Self {
        Self { stiffness, damping }
    }

    /// Pill → bar morph. ζ ≈ 0.81, so ~3% overshoot: snappy, not bouncy.
    pub fn snappy() -> Self {
        Self::new(260.0, 26.0)
    }

    /// Opacity and colour. ζ ≈ 1.03, no overshoot.
    pub fn smooth() -> Self {
        Self::new(380.0, 40.0)
    }
}

/// Settle thresholds. Scaled by the target magnitude so a 760 px width and a
/// 0.3 opacity settle at comparable visual precision.
const SETTLE_POS: f32 = 0.0005;
const SETTLE_VEL: f32 = 0.005;
const MAX_STEP: f32 = 1.0 / 240.0;
const MAX_DT: f32 = 0.05;

#[derive(Clone, Copy, Debug, Default)]
pub struct Animated {
    pub value: f32,
    pub velocity: f32,
}

impl Animated {
    pub fn new(value: f32) -> Self {
        Self {
            value,
            velocity: 0.0,
        }
    }

    /// Advance toward `target` by `dt` seconds. Returns `true` while still
    /// moving — that return value is what decides whether the render loop
    /// schedules another frame or parks itself back at 0% CPU.
    pub fn advance(&mut self, spring: Spring, target: f32, dt: f32) -> bool {
        if dt <= 0.0 {
            return !self.is_settled(target);
        }
        let mut remaining = dt.min(MAX_DT);
        while remaining > 0.0 {
            let h = remaining.min(MAX_STEP);
            let accel = -spring.stiffness * (self.value - target) - spring.damping * self.velocity;
            self.velocity += accel * h;
            self.value += self.velocity * h;
            remaining -= h;
        }
        if self.is_settled(target) {
            self.value = target;
            self.velocity = 0.0;
            false
        } else {
            true
        }
    }

    pub fn is_settled(&self, target: f32) -> bool {
        let pos_eps = SETTLE_POS * (1.0 + target.abs());
        (self.value - target).abs() < pos_eps && self.velocity.abs() < SETTLE_VEL
    }

    /// Jump without animation (first frame, reduced motion, seek).
    pub fn snap(&mut self, value: f32) {
        self.value = value;
        self.velocity = 0.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(a: &mut Animated, spring: Spring, target: f32, frames: usize) -> f32 {
        let dt = 1.0 / 60.0;
        let mut peak = a.value;
        for _ in 0..frames {
            a.advance(spring, target, dt);
            peak = peak.max(a.value);
        }
        peak
    }

    #[test]
    fn settles_within_a_second() {
        let mut a = Animated::new(0.0);
        let mut moving = true;
        let mut frames = 0;
        while moving && frames < 240 {
            moving = a.advance(Spring::snappy(), 760.0, 1.0 / 60.0);
            frames += 1;
        }
        assert!(!moving, "spring did not settle");
        assert!(frames <= 60, "settled too slowly: {frames} frames");
        assert_eq!(a.value, 760.0);
    }

    #[test]
    fn snappy_overshoots_a_little_not_a_lot() {
        let mut a = Animated::new(0.0);
        let peak = run(&mut a, Spring::snappy(), 760.0, 120);
        let overshoot = (peak - 760.0) / 760.0;
        assert!(overshoot > 0.0, "expected some overshoot, got none");
        assert!(overshoot < 0.08, "overshoot too large: {overshoot}");
    }

    #[test]
    fn smooth_does_not_overshoot() {
        let mut a = Animated::new(1.0);
        let peak = run(&mut a, Spring::smooth(), 0.0, 120);
        assert!(peak <= 1.0 + 1e-4, "smooth spring overshot to {peak}");
    }

    #[test]
    fn large_dt_cannot_explode() {
        let mut a = Animated::new(0.0);
        a.advance(Spring::snappy(), 760.0, 5.0); // a 5 s stall
        assert!(a.value.is_finite() && a.value <= 900.0, "value {}", a.value);
    }

    #[test]
    fn snap_is_instant() {
        let mut a = Animated::new(0.0);
        a.snap(1.0);
        assert_eq!(a.value, 1.0);
        assert_eq!(a.velocity, 0.0);
        assert!(!a.advance(Spring::smooth(), 1.0, 1.0 / 60.0));
    }
}
