//! Asymmetric first-order exponential smoothing for anti-flicker sustain pedal (`CC64`) visuals.

use crate::error::CoreError;

/// Default attack time constant when depressing the sustain pedal (`180 ms`).
pub const DEFAULT_ATTACK_TAU_SEC: f32 = 0.18;
/// Default release time constant when lifting the sustain pedal (`520 ms`).
pub const DEFAULT_RELEASE_TAU_SEC: f32 = 0.52;

/// Asymmetric exponential smoothing filter preventing visual flicker during rapid legato re-pedaling.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PedalSmoother {
    attack_tau_sec: f32,
    release_tau_sec: f32,
    current: f32,
}

impl Default for PedalSmoother {
    fn default() -> Self {
        Self {
            attack_tau_sec: DEFAULT_ATTACK_TAU_SEC,
            release_tau_sec: DEFAULT_RELEASE_TAU_SEC,
            current: 0.0,
        }
    }
}

impl PedalSmoother {
    /// Creates a new `PedalSmoother` with custom attack and release time constants (in seconds).
    pub fn new(attack_tau_sec: f32, release_tau_sec: f32) -> Result<Self, CoreError> {
        if !attack_tau_sec.is_finite() || attack_tau_sec <= 0.0 {
            return Err(CoreError::InvalidTimeConstant {
                name: "attack_tau_sec",
                value: attack_tau_sec,
            });
        }
        if !release_tau_sec.is_finite() || release_tau_sec <= 0.0 {
            return Err(CoreError::InvalidTimeConstant {
                name: "release_tau_sec",
                value: release_tau_sec,
            });
        }
        Ok(Self {
            attack_tau_sec,
            release_tau_sec,
            current: 0.0,
        })
    }

    /// Returns the configured attack time constant in seconds.
    #[inline]
    #[must_use]
    pub const fn attack_tau_sec(self) -> f32 {
        self.attack_tau_sec
    }

    /// Returns the configured release time constant in seconds.
    #[inline]
    #[must_use]
    pub const fn release_tau_sec(self) -> f32 {
        self.release_tau_sec
    }

    /// Returns the current smoothed pedal intensity in `[0.0, 1.0]`.
    #[inline]
    #[must_use]
    pub const fn value(self) -> f32 {
        self.current
    }

    /// Immediately resets the smoothed output to `0.0`.
    #[inline]
    pub fn reset(&mut self) {
        self.current = 0.0;
    }

    /// Immediately snaps the smoothed output to `target` (e.g., on SMF seek / MIDI State Chase).
    #[inline]
    pub fn snap_to(&mut self, target: f32) {
        self.current = if target.is_finite() {
            target.clamp(0.0, 1.0)
        } else {
            0.0
        };
    }

    /// Advances the filter by `dt_sec` toward normalized `target` (`0.0..=1.0`) and returns the
    /// new smoothed value.
    #[inline]
    pub fn update(&mut self, target: f32, dt_sec: f32) -> f32 {
        if !dt_sec.is_finite() || dt_sec <= 0.0 {
            return self.current;
        }
        let clamped_target = if target.is_finite() {
            target.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let tau = if clamped_target >= self.current {
            self.attack_tau_sec
        } else {
            self.release_tau_sec
        };
        let alpha = 1.0 - (-dt_sec / tau).exp();
        self.current = (self.current + alpha * (clamped_target - self.current)).clamp(0.0, 1.0);
        self.current
    }

    /// Advances the filter by `dt_sec` toward a raw MIDI `CC64` value (`0..=127`).
    #[inline]
    pub fn update_cc64(&mut self, cc64: u8, dt_sec: f32) -> f32 {
        let target = f32::from(cc64.min(127)) / 127.0;
        self.update(target, dt_sec)
    }

    /// Returns `true` when the smoothed value has decayed below `threshold` (e.g., `0.005`).
    #[inline]
    #[must_use]
    pub fn is_below(self, threshold: f32) -> bool {
        self.current < threshold
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attack_and_release_match_exponential_time_constants() {
        let mut smoother = PedalSmoother::default();
        // After 1 attack time constant (0.18s) from 0 -> 1, value should be ~1 - 1/e (~0.6321).
        let v_attack = smoother.update(1.0, DEFAULT_ATTACK_TAU_SEC);
        let expected_attack = 1.0 - (-1.0_f32).exp();
        assert!((v_attack - expected_attack).abs() < 1e-4);

        // Snap to 1.0 and release for 1 release time constant (0.52s) => ~1/e (~0.3679).
        smoother.snap_to(1.0);
        let v_release = smoother.update(0.0, DEFAULT_RELEASE_TAU_SEC);
        let expected_release = (-1.0_f32).exp();
        assert!((v_release - expected_release).abs() < 1e-4);
    }

    #[test]
    fn rapid_legato_repedal_does_not_flicker_to_zero() {
        let mut smoother = PedalSmoother::default();
        smoother.snap_to(1.0);
        // Simulate a quick 40ms pedal lift during legato re-pedaling (2 frames at 50fps).
        let dip = smoother.update_cc64(0, 0.04);
        assert!(
            dip > 0.90,
            "40ms legato lift should remain smooth without dropping sharply: {dip}"
        );
        // Re-depress pedal immediately.
        let recover = smoother.update_cc64(127, 0.04);
        assert!(recover > dip);
    }
}
