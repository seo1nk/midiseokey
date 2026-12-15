//! Continuous Fritsch-Carlson Monotone Cubic Hermite Spline velocity curves.
//!
//! Preserves full 14-bit+ floating-point touch resolution (`0.0..=1.0`) without quantizing
//! down to a 128-entry lookup table, and provides independent or linked Audio / Visual pairs.

use crate::cc88::{MAX_VELOCITY_14BIT, normalize_velocity_14bit};
use crate::error::CoreError;
use serde::{Deserialize, Serialize};

/// A single normalized `(x, y)` control point on `[0.0, 1.0]^2`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ControlPoint {
    /// Input normalized velocity in `[0.0, 1.0]`.
    pub x: f32,
    /// Output normalized velocity in `[0.0, 1.0]`.
    pub y: f32,
}

impl ControlPoint {
    /// Creates a new control point.
    #[inline]
    #[must_use]
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }
}

/// Built-in velocity curve presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VelocityCurvePreset {
    /// Easier to reach loud dynamics (boosts soft and mid velocities).
    Soft,
    /// 1:1 identity response.
    Linear,
    /// Requires firmer keystrokes to reach loud dynamics (expands pianissimo control).
    Hard,
}

/// Continuous Fritsch-Carlson monotone cubic Hermite spline velocity curve.
#[derive(Debug, Clone, PartialEq)]
pub struct VelocityCurve {
    points: Vec<ControlPoint>,
    tangents: Vec<f32>,
}

impl VelocityCurve {
    /// Constructs a monotone cubic Hermite spline from control points.
    ///
    /// Requires at least 2 points with finite coordinates in `[0.0, 1.0]`, strictly increasing
    /// `x`, and non-decreasing `y`.
    pub fn new(points: Vec<ControlPoint>) -> Result<Self, CoreError> {
        if points.len() < 2 {
            return Err(CoreError::TooFewControlPoints {
                count: points.len(),
            });
        }

        for (i, pt) in points.iter().enumerate() {
            if !pt.x.is_finite()
                || !pt.y.is_finite()
                || !(0.0..=1.0).contains(&pt.x)
                || !(0.0..=1.0).contains(&pt.y)
            {
                return Err(CoreError::InvalidControlPoint {
                    index: i,
                    x: pt.x,
                    y: pt.y,
                });
            }
            if i > 0 {
                let prev = points[i - 1];
                if prev.x >= pt.x {
                    return Err(CoreError::NonIncreasingControlPointX {
                        index: i,
                        prev_x: prev.x,
                        curr_x: pt.x,
                    });
                }
                if prev.y > pt.y {
                    return Err(CoreError::DecreasingControlPointY {
                        index: i,
                        prev_y: prev.y,
                        curr_y: pt.y,
                    });
                }
            }
        }

        let tangents = compute_fritsch_carlson_tangents(&points);
        Ok(Self { points, tangents })
    }

    /// Constructs a built-in preset curve (`Soft`, `Linear`, or `Hard`).
    #[must_use]
    pub fn from_preset(preset: VelocityCurvePreset) -> Self {
        let points = match preset {
            VelocityCurvePreset::Soft => vec![
                ControlPoint::new(0.0, 0.0),
                ControlPoint::new(0.25, 0.38),
                ControlPoint::new(0.55, 0.72),
                ControlPoint::new(1.0, 1.0),
            ],
            VelocityCurvePreset::Linear => vec![
                ControlPoint::new(0.0, 0.0),
                ControlPoint::new(0.5, 0.5),
                ControlPoint::new(1.0, 1.0),
            ],
            VelocityCurvePreset::Hard => vec![
                ControlPoint::new(0.0, 0.0),
                ControlPoint::new(0.45, 0.28),
                ControlPoint::new(0.75, 0.62),
                ControlPoint::new(1.0, 1.0),
            ],
        };
        let tangents = compute_fritsch_carlson_tangents(&points);
        Self { points, tangents }
    }

    /// Default visual velocity curve (lifts very soft `pp` notes slightly so they remain legible).
    #[must_use]
    pub fn default_visual() -> Self {
        let points = vec![
            ControlPoint::new(0.0, 0.08),
            ControlPoint::new(0.5, 0.58),
            ControlPoint::new(1.0, 1.0),
        ];
        let tangents = compute_fritsch_carlson_tangents(&points);
        Self { points, tangents }
    }

    /// Returns the curve's control points.
    #[inline]
    #[must_use]
    pub fn control_points(&self) -> &[ControlPoint] {
        &self.points
    }

    /// Evaluates the spline continuously for an input velocity in `[0.0, 1.0]`.
    #[must_use]
    pub fn evaluate(&self, input: f32) -> f32 {
        if !input.is_finite() {
            return 0.0;
        }
        let x = input.clamp(0.0, 1.0);
        let n = self.points.len();
        if x <= self.points[0].x {
            return self.points[0].y;
        }
        if x >= self.points[n - 1].x {
            return self.points[n - 1].y;
        }

        // Find interval [k, k+1] such that points[k].x <= x < points[k+1].x.
        let pos = self.points.partition_point(|p| p.x <= x);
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

    /// Evaluates a 7-bit MIDI velocity (`0..=127`) and returns a mapped 7-bit velocity (`0..=127`).
    #[must_use]
    pub fn evaluate_u7(&self, velocity_u7: u8) -> u8 {
        if velocity_u7 == 0 {
            return 0;
        }
        let norm = f32::from(velocity_u7.min(127)) / 127.0;
        let out = (self.evaluate(norm) * 127.0).round();
        (out as u8).clamp(1, 127)
    }

    /// Evaluates a 14-bit CA-031 velocity (`0..=16383`) and returns a mapped 14-bit velocity (`0..=16383`).
    #[must_use]
    pub fn evaluate_u14(&self, velocity_u14: u16) -> u16 {
        if velocity_u14 == 0 {
            return 0;
        }
        let norm = normalize_velocity_14bit(velocity_u14);
        let out = (self.evaluate(norm) * f32::from(MAX_VELOCITY_14BIT)).round();
        (out as u16).clamp(1, MAX_VELOCITY_14BIT)
    }
}

impl Default for VelocityCurve {
    fn default() -> Self {
        Self::from_preset(VelocityCurvePreset::Linear)
    }
}

/// Paired Audio and Visual velocity curves with optional linking.
#[derive(Debug, Clone, PartialEq)]
pub struct VelocityCurvePair {
    /// Curve applied to velocity sent to the sound engine / plugin instrument.
    pub audio: VelocityCurve,
    /// Curve applied to visual color, luminance, and glow mapping.
    pub visual: VelocityCurve,
    /// When `true`, visual evaluation mirrors the `audio` curve directly.
    pub link_visual_to_audio: bool,
}

impl Default for VelocityCurvePair {
    fn default() -> Self {
        Self {
            audio: VelocityCurve::from_preset(VelocityCurvePreset::Linear),
            visual: VelocityCurve::default_visual(),
            link_visual_to_audio: false,
        }
    }
}

impl VelocityCurvePair {
    /// Creates a new Audio / Visual curve pair.
    #[must_use]
    pub fn new(audio: VelocityCurve, visual: VelocityCurve, link_visual_to_audio: bool) -> Self {
        Self {
            audio,
            visual,
            link_visual_to_audio,
        }
    }

    /// Evaluates the audio velocity curve for a normalized input velocity in `[0.0, 1.0]`.
    #[inline]
    #[must_use]
    pub fn evaluate_audio(&self, velocity_norm: f32) -> f32 {
        self.audio.evaluate(velocity_norm)
    }

    /// Evaluates the visual velocity curve (or the audio curve when `link_visual_to_audio` is `true`).
    #[inline]
    #[must_use]
    pub fn evaluate_visual(&self, velocity_norm: f32) -> f32 {
        if self.link_visual_to_audio {
            self.audio.evaluate(velocity_norm)
        } else {
            self.visual.evaluate(velocity_norm)
        }
    }
}

/// Computes Fritsch-Carlson monotone Hermite tangents for sorted, monotonic control points.
fn compute_fritsch_carlson_tangents(points: &[ControlPoint]) -> Vec<f32> {
    let n = points.len();
    let mut secants = Vec::with_capacity(n - 1);
    for i in 0..(n - 1) {
        let dx = points[i + 1].x - points[i].x;
        let dy = points[i + 1].y - points[i].y;
        secants.push(dy / dx);
    }

    let mut tangents = vec![0.0_f32; n];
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_are_strictly_monotonic_and_ordered_soft_linear_hard() {
        let soft = VelocityCurve::from_preset(VelocityCurvePreset::Soft);
        let linear = VelocityCurve::from_preset(VelocityCurvePreset::Linear);
        let hard = VelocityCurve::from_preset(VelocityCurvePreset::Hard);

        for curve in [&soft, &linear, &hard] {
            let mut prev = -1.0_f32;
            for step in 0..=1000 {
                let x = step as f32 / 1000.0;
                let y = curve.evaluate(x);
                assert!(
                    y >= prev - 1e-6,
                    "curve violated monotonicity at x={x}: {prev} -> {y}"
                );
                assert!((0.0..=1.0).contains(&y));
                prev = y;
            }
        }

        // At mid-velocity, Soft > Linear > Hard.
        assert!(soft.evaluate(0.5) > linear.evaluate(0.5));
        assert!(linear.evaluate(0.5) > hard.evaluate(0.5));
        assert!((linear.evaluate(0.37) - 0.37).abs() < 1e-5);
    }

    #[test]
    fn high_resolution_14bit_distinguishes_adjacent_steps() {
        let soft = VelocityCurve::from_preset(VelocityCurvePreset::Soft);
        let a = soft.evaluate(normalize_velocity_14bit(8000));
        let b = soft.evaluate(normalize_velocity_14bit(8001));
        assert!(b > a, "continuous spline must preserve 14-bit resolution");
    }

    #[test]
    fn flat_plateau_has_zero_overshoot() -> Result<(), CoreError> {
        let curve = VelocityCurve::new(vec![
            ControlPoint::new(0.0, 0.0),
            ControlPoint::new(0.3, 0.5),
            ControlPoint::new(0.7, 0.5),
            ControlPoint::new(1.0, 1.0),
        ])?;
        for step in 30..=70 {
            let x = step as f32 / 100.0;
            let y = curve.evaluate(x);
            assert!((y - 0.5).abs() < 1e-5, "expected flat plateau 0.5, got {y}");
        }
        Ok(())
    }

    #[test]
    fn velocity_curve_pair_respects_link_flag() {
        let mut pair = VelocityCurvePair::new(
            VelocityCurve::from_preset(VelocityCurvePreset::Hard),
            VelocityCurve::from_preset(VelocityCurvePreset::Soft),
            false,
        );
        assert!(pair.evaluate_visual(0.5) > pair.evaluate_audio(0.5));

        pair.link_visual_to_audio = true;
        assert!((pair.evaluate_visual(0.5) - pair.evaluate_audio(0.5)).abs() < 1e-6);
    }
}
