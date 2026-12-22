//! Two sound cards never run at exactly the same rate. Hold the delay between
//! them where it settled by reading Master PCM marginally faster or slower.
//! The performer's Monitor is never resampled.
use std::f64::consts::PI;

const TAPS: usize = 16;
const PHASES: usize = 256;
/// Frames kept from before the read position.
pub(super) const BEFORE: usize = TAPS / 2 - 1;
/// Frames needed beyond the last read position, including that frame.
pub(super) const AFTER: usize = TAPS / 2 + 1;

/// Learn the natural delay for this long before correcting it.
const SETTLE_SEC: f64 = 2.;
/// Then ignore scheduling jitter by averaging over this long.
const FILTER_SEC: f64 = 0.5;
/// Remove a deviation over about this long.
const RETURN_SEC: f64 = 3.;
/// Extra delay once Master proves to be the faster device. Leaves room for the
/// filter's look-ahead and the small error that keeps the correction running.
const CUSHION_US: f64 = 3_000.;
/// Devices on one clock stay inside this range and pass through bit for bit.
const TOLERANCE_US: f64 = 250.;
/// 0.2 percent, about three cents. Real devices differ by a tenth of that.
const MAX_STEP: f64 = 0.002;

/// Turns the measured delay into a reading speed.
#[derive(Default)]
pub(super) struct Servo {
    age: f64,
    level_us: f64,
    hold_us: Option<f64>,
    cushioned: bool,
}

impl Servo {
    /// Frames to read per output frame. More than one shortens the delay.
    pub fn update(&mut self, delay_us: f64, seconds: f64) -> f64 {
        self.age += seconds;
        // A plain average while settling.
        let window = if self.age < SETTLE_SEC {
            self.age
        } else {
            FILTER_SEC
        };
        let weight = (seconds / window).min(1.);
        self.level_us += weight * (delay_us - self.level_us);
        if self.age < SETTLE_SEC {
            return 1.;
        }
        let hold = self.hold_us.get_or_insert(self.level_us);
        if !self.cushioned && self.level_us < *hold - TOLERANCE_US {
            *hold += CUSHION_US;
            self.cushioned = true;
        }
        let error = self.level_us - *hold;
        let excess = error - error.clamp(-TOLERANCE_US, TOLERANCE_US);
        1. + (excess * 1e-6 / RETURN_SEC).clamp(-MAX_STEP, MAX_STEP)
    }
}

/// Windowed sinc for ratios next to one. Built off the audio thread.
pub(super) struct Kernel(Box<[[f32; TAPS]]>);

impl Kernel {
    pub fn new() -> Self {
        Self(
            (0..=PHASES)
                .map(|phase| {
                    let frac = phase as f64 / PHASES as f64;
                    let taps: [f64; TAPS] = std::array::from_fn(|i| {
                        let x = i as f64 - BEFORE as f64 - frac;
                        if x.abs() < 1e-9 {
                            return 1.;
                        }
                        let w = PI * (x / (TAPS / 2) as f64).clamp(-1., 1.);
                        let window = 0.42 + 0.5 * w.cos() + 0.08 * (2. * w).cos();
                        (PI * x).sin() / (PI * x) * window
                    });
                    let sum: f64 = taps.iter().sum();
                    taps.map(|v| (v / sum) as f32)
                })
                .collect(),
        )
    }

    /// Value `frac` of the way from tap [BEFORE] to the following one.
    pub fn at(&self, frac: f64, frame: impl Fn(usize) -> [f32; 2]) -> [f32; 2] {
        let position = frac.clamp(0., 1.) * PHASES as f64;
        let index = (position as usize).min(PHASES - 1);
        let blend = (position - index as f64) as f32;
        let mut out = [0f32; 2];
        for (i, (a, b)) in self.0[index].iter().zip(&self.0[index + 1]).enumerate() {
            let gain = a + blend * (b - a);
            let [l, r] = frame(i);
            out[0] += gain * l;
            out[1] += gain * r;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interpolation_is_transparent_for_audible_tones_at_every_phase() {
        let kernel = Kernel::new();
        for hz in [0., 440., 4_186., 10_000.] {
            let wave = |t: f64| (std::f64::consts::TAU * hz * t / 48_000. + 0.7).sin();
            for step in 0..=1_000 {
                let frac = f64::from(step) / 1_000.;
                let [l, r] = kernel.at(frac, |i| {
                    let v = wave(i as f64 - BEFORE as f64) as f32;
                    [v, -v]
                });
                let error = (f64::from(l) - wave(frac)).abs();
                assert!(error < 1e-3, "{hz} Hz at {frac} differs by {error}");
                assert_eq!(l, -r);
            }
        }
    }

    #[test]
    fn servo_waits_ignores_jitter_and_limits_its_correction() {
        let mut servo = Servo::default();
        for i in 0..4_000 {
            let jitter = if i % 2 == 0 { 200. } else { -200. };
            assert_eq!(servo.update(20_000. + jitter, 0.005), 1.);
        }
        for _ in 0..4_000 {
            servo.update(25_000., 0.005);
        }
        assert!(servo.update(25_000., 0.005) > 1.0004);
        for _ in 0..4_000 {
            servo.update(900_000., 0.005);
        }
        assert_eq!(servo.update(900_000., 0.005), 1. + MAX_STEP);
    }
}
