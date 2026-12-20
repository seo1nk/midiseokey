//! Shared piano body envelope parameters for synthesis and visual projection.

/// Initial gain before the soft pedal, velocity in 0..=1.
#[inline]
pub fn strike_gain(velocity: f32) -> f32 {
    0.12 + 0.88 * velocity.powf(1.35)
}

/// Free and damped decay time constants in seconds, from A0 to C8.
#[inline]
pub fn decay_times(pitch: u8) -> (f32, f32) {
    let position = ((f32::from(pitch) - 21.0) / 87.0).clamp(0.0, 1.0);
    (6.5 * 0.115_f32.powf(position), 0.145 - 0.080 * position)
}

/// Fraction of free decay for a continuous CC64 pedal.
#[inline]
pub fn damper_lift(sustain_norm: f32) -> f32 {
    let t = ((sustain_norm - 0.15) / 0.60).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}
