//! Lock-free `TripleBuffer` bridge for continuous Fritsch-Carlson audio [`VelocityCurve`] updates.
//!
//! Per `docs/architecture.md` §4.2 & §6.2:
//! - Adjusting the audio velocity curve from the UI publishes a fixed-size `Copy` spline snapshot
//!   through `triple_buffer` without touching any loaded plugin slots or interrupting sounding notes.
//! - The audio thread reads the latest snapshot in O(1) wait-free time and evaluates continuous
//!   14-bit+ floating-point velocities (`0.0..=1.0`) without quantizing down to a 128-entry LUT.

use msk_core::{ControlPoint, MAX_VELOCITY_14BIT, VelocityCurve, VelocityCurvePreset};
use triple_buffer::{Input, Output, TripleBuffer};

/// Maximum control points stored inline in a real-time [`RtVelocityCurve`] snapshot (`Copy`, zero heap).
pub const MAX_RT_VELOCITY_POINTS: usize = 32;

/// Fixed-capacity, `Copy`, zero-allocation Fritsch-Carlson monotone cubic Hermite spline snapshot
/// suitable for wait-free transfer via `TripleBuffer`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RtVelocityCurve {
    points: [ControlPoint; MAX_RT_VELOCITY_POINTS],
    tangents: [f32; MAX_RT_VELOCITY_POINTS],
    len: usize,
}

impl Default for RtVelocityCurve {
    fn default() -> Self {
        Self::from_curve(&VelocityCurve::from_preset(VelocityCurvePreset::Linear))
    }
}

impl RtVelocityCurve {
    /// Converts a domain [`VelocityCurve`] into an inline `Copy` real-time spline snapshot.
    ///
    /// If `curve` has more than [`MAX_RT_VELOCITY_POINTS`] control points, it is uniformly
    /// resampled across `[0.0, 1.0]` preserving endpoints and monotonicity.
    #[must_use]
    pub fn from_curve(curve: &VelocityCurve) -> Self {
        let src = curve.control_points();
        let mut points = [ControlPoint::new(0.0, 0.0); MAX_RT_VELOCITY_POINTS];
        let len: usize;

        if src.len() <= MAX_RT_VELOCITY_POINTS && src.len() >= 2 {
            len = src.len();
            points[..len].copy_from_slice(src);
        } else {
            len = MAX_RT_VELOCITY_POINTS;
            for (i, slot) in points.iter_mut().enumerate().take(len) {
                let x = (i as f32) / ((len - 1) as f32);
                *slot = ControlPoint::new(x, curve.evaluate(x));
            }
        }

        let tangents = compute_tangents_inline(&points, len);
        Self {
            points,
            tangents,
            len,
        }
    }

    /// Evaluates the continuous spline for an input normalized velocity in `[0.0, 1.0]`.
    #[inline]
    #[must_use]
    pub fn evaluate(&self, input: f32) -> f32 {
        if !input.is_finite() || self.len < 2 {
            return 0.0;
        }
        let x = input.clamp(0.0, 1.0);
        let n = self.len;
        if x <= self.points[0].x {
            return self.points[0].y;
        }
        if x >= self.points[n - 1].x {
            return self.points[n - 1].y;
        }

        let pos = self.points[..n].partition_point(|p| p.x <= x);
        let k = pos.saturating_sub(1).min(n - 2);

        let p0 = self.points[k];
        let p1 = self.points[k + 1];
        let h = p1.x - p0.x;
        let t = (x - p0.x) / h;
        let t2 = t * t;
        let t3 = t2 * t;

        let h00 = 2.0 * t3 - 3.0 * t2 + 1.0;
        let h10 = t3 - 2.0 * t2 + t;
        let h01 = -2.0 * t3 + 3.0 * t2;
        let h11 = t3 - t2;

        let y = h00 * p0.y
            + h10 * h * self.tangents[k]
            + h01 * p1.y
            + h11 * h * self.tangents[k + 1];
        y.clamp(0.0, 1.0)
    }

    /// Maps a normalized velocity through the curve and returns both `(velocity_norm, velocity_14bit)`.
    #[inline]
    #[must_use]
    pub fn evaluate_with_14bit(&self, input_norm: f32) -> (f32, u16) {
        let out_norm = self.evaluate(input_norm);
        let raw_14 = ((out_norm * f32::from(MAX_VELOCITY_14BIT)).round() as u16)
            .clamp(1, MAX_VELOCITY_14BIT);
        (out_norm, raw_14)
    }
}

fn compute_tangents_inline(
    points: &[ControlPoint; MAX_RT_VELOCITY_POINTS],
    n: usize,
) -> [f32; MAX_RT_VELOCITY_POINTS] {
    let mut secants = [0.0_f32; MAX_RT_VELOCITY_POINTS];
    for i in 0..(n - 1) {
        let dx = points[i + 1].x - points[i].x;
        let dy = points[i + 1].y - points[i].y;
        secants[i] = if dx > 0.0 { dy / dx } else { 0.0 };
    }

    let mut tangents = [0.0_f32; MAX_RT_VELOCITY_POINTS];
    tangents[0] = secants[0];
    tangents[n - 1] = secants[n - 2];

    for i in 1..(n - 1) {
        if secants[i - 1] == 0.0 || secants[i] == 0.0 {
            tangents[i] = 0.0;
        } else {
            tangents[i] = 0.5 * (secants[i - 1] + secants[i]);
        }
    }

    for i in 0..(n - 1) {
        let d = secants[i];
        if d == 0.0 {
            tangents[i] = 0.0;
            tangents[i + 1] = 0.0;
            continue;
        }
        let alpha = tangents[i] / d;
        let beta = tangents[i + 1] / d;
        let norm_sq = alpha * alpha + beta * beta;
        if norm_sq > 9.0 {
            let tau = 3.0 / norm_sq.sqrt();
            tangents[i] = tau * alpha * d;
            tangents[i + 1] = tau * beta * d;
        }
    }

    tangents
}

/// UI-side wait-free publisher for live [`VelocityCurve`] updates.
pub struct VelocityCurvePublisher {
    input: Input<RtVelocityCurve>,
}

impl VelocityCurvePublisher {
    /// Publishes a new continuous [`VelocityCurve`] immediately to the audio thread.
    pub fn publish(&mut self, curve: &VelocityCurve) {
        self.input.write(RtVelocityCurve::from_curve(curve));
    }

    /// Publishes a pre-converted [`RtVelocityCurve`] immediately to the audio thread.
    #[inline]
    pub fn publish_rt(&mut self, curve: RtVelocityCurve) {
        self.input.write(curve);
    }
}

/// Audio-thread wait-free consumer for the latest [`RtVelocityCurve`].
pub struct VelocityCurveConsumer {
    output: Output<RtVelocityCurve>,
}

impl VelocityCurveConsumer {
    /// Returns a zero-allocation reference to the most recently published [`RtVelocityCurve`].
    #[inline]
    pub fn latest(&mut self) -> &RtVelocityCurve {
        self.output.read()
    }
}

/// Creates a paired `(VelocityCurvePublisher, VelocityCurveConsumer)` backed by `TripleBuffer`.
#[must_use]
pub fn create_velocity_curve_bridge(
    initial: &VelocityCurve,
) -> (VelocityCurvePublisher, VelocityCurveConsumer) {
    let tb = TripleBuffer::new(&RtVelocityCurve::from_curve(initial));
    let (input, output) = tb.split();
    (
        VelocityCurvePublisher { input },
        VelocityCurveConsumer { output },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn triple_buffer_reflects_continuous_curve_changes_immediately_and_matches_core() {
        let linear = VelocityCurve::from_preset(VelocityCurvePreset::Linear);
        let soft = VelocityCurve::from_preset(VelocityCurvePreset::Soft);
        let hard = VelocityCurve::from_preset(VelocityCurvePreset::Hard);

        let (mut pub_handle, mut cons_handle) = create_velocity_curve_bridge(&linear);
        assert!((cons_handle.latest().evaluate(0.5) - 0.5).abs() < 1e-6);

        pub_handle.publish(&soft);
        for step in 0..=100 {
            let x = step as f32 / 100.0;
            let diff = (cons_handle.latest().evaluate(x) - soft.evaluate(x)).abs();
            assert!(diff < 1e-6, "RtVelocityCurve diverged at x={x}: diff={diff}");
        }

        pub_handle.publish(&hard);
        assert!(cons_handle.latest().evaluate(0.5) < 0.5);
        assert!((cons_handle.latest().evaluate(0.5) - hard.evaluate(0.5)).abs() < 1e-6);
    }
}
