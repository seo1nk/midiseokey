//! Lets the player hear an export while it is written. A copy of the sound
//! joins the output after everything the player hears live, so nothing waits
//! for it, and it reaches neither the file nor Master.
use rtrb::{Consumer, Producer, RingBuffer};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// Worker side. Whatever does not fit is only missing from the speakers.
pub(crate) struct Speaker {
    pcm: Producer<[f32; 2]>,
    on: Arc<AtomicBool>,
    /// Length of a fade in samples.
    fade: usize,
}

/// Callback side. Neither allocates nor waits.
pub(super) struct Ear {
    pcm: Consumer<[f32; 2]>,
    on: Arc<AtomicBool>,
    /// Sound collected before playing, against the uneven pace of the worker.
    cushion: usize,
    primed: bool,
    last: [f32; 2],
    gain: f32,
    /// Change of gain per sample. A sudden start or stop would click.
    fade: f32,
}

pub(super) fn pair(rate: u32) -> (Speaker, Ear) {
    let (tx, rx) = RingBuffer::new(rate as usize);
    let on = Arc::<AtomicBool>::default();
    let speaker = Speaker {
        pcm: tx,
        on: on.clone(),
        fade: rate as usize / 100 + 1,
    };
    let ear = Ear {
        pcm: rx,
        on,
        cushion: rate as usize / 10,
        primed: false,
        last: [0.; 2],
        gain: 0.,
        fade: 100. / rate as f32,
    };
    (speaker, ear)
}

impl Speaker {
    /// Silence for the fade, which would swallow a first note without it.
    pub fn begin(&mut self) {
        let count = self.fade.min(self.pcm.slots());
        if let Ok(chunk) = self.pcm.write_chunk_uninit(count) {
            chunk.fill_from_iter(std::iter::repeat([0.; 2]));
        }
    }

    pub fn play(&mut self, left: &[f32], right: &[f32]) {
        let count = left.len().min(self.pcm.slots());
        if let Ok(chunk) = self.pcm.write_chunk_uninit(count) {
            chunk.fill_from_iter(left.iter().zip(right).map(|(&l, &r)| [l, r]));
        }
        self.on.store(true, Ordering::Release);
    }

    /// Nothing is played until the next [`Self::play`]. What is left fades out.
    pub fn stop(&mut self) {
        self.on.store(false, Ordering::Release);
    }
}

impl Ear {
    pub fn mix(&mut self, left: &mut [f32], right: &mut [f32]) {
        let on = self.on.load(Ordering::Acquire);
        let mut ready = self.pcm.slots();
        if !on && self.gain == 0. {
            self.primed = false;
            if ready > 0
                && let Ok(chunk) = self.pcm.read_chunk(ready)
            {
                chunk.commit_all();
            }
            return;
        }
        for (l, r) in left.iter_mut().zip(right) {
            self.primed = on && (ready >= self.cushion || self.primed && ready > 0);
            if self.primed
                && let Ok(frame) = self.pcm.pop()
            {
                self.last = frame.map(|s| if s.is_finite() { s } else { 0. });
                ready -= 1;
            }
            let change = if self.primed { self.fade } else { -self.fade };
            self.gain = (self.gain + change).clamp(0., 1.);
            *l += self.last[0] * self.gain;
            *r += self.last[1] * self.gain;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    fn hear(ear: &mut Ear, frames: usize) -> Vec<f32> {
        // The player's own sound stays underneath.
        let (mut left, mut right) = (vec![0.25; frames], vec![0.25; frames]);
        ear.mix(&mut left, &mut right);
        assert!(
            left.iter()
                .zip(&right)
                .all(|(l, r)| (l + r - 0.5).abs() < 1e-6)
        );
        left.iter().map(|l| l - 0.25).collect()
    }

    fn largest_step(sound: &[f32]) -> f32 {
        let steps = sound.windows(2).map(|w| (w[1] - w[0]).abs());
        steps.fold(0., f32::max)
    }

    #[test]
    fn it_waits_for_a_cushion_and_neither_starts_nor_stops_with_a_click() {
        let (mut speaker, mut ear) = pair(RATE);
        assert_eq!(hear(&mut ear, 64), [0.; 64]);
        let play = |speaker: &mut Speaker, n: usize| {
            speaker.play(&vec![0.5; n], &vec![-0.5; n]);
        };
        play(&mut speaker, 4_799);
        assert_eq!(hear(&mut ear, 64), [0.; 64]);
        play(&mut speaker, 1);
        let mut sound = hear(&mut ear, 1_000);
        assert_eq!(sound.last(), Some(&0.5));
        // The worker falls behind, and catches up.
        sound.extend(hear(&mut ear, 8_000));
        assert_eq!(sound.last(), Some(&0.));
        play(&mut speaker, 4_800);
        sound.extend(hear(&mut ear, 1_000));
        assert_eq!(sound.last(), Some(&0.5));
        speaker.stop();
        sound.extend(hear(&mut ear, 1_000));
        assert_eq!(sound.last(), Some(&0.));
        assert!(largest_step(&sound) < 0.002, "{}", largest_step(&sound));

        // Nothing of it is left for the next time.
        assert_eq!(hear(&mut ear, 64), [0.; 64]);
        play(&mut speaker, 4_799);
        assert_eq!(hear(&mut ear, 64), [0.; 64]);
    }

    #[test]
    fn more_than_fits_is_left_out() {
        let (mut speaker, mut ear) = pair(RATE);
        for _ in 0..3 {
            speaker.play(&vec![0.5; 30_000], &vec![-0.5; 30_000]);
        }
        assert_eq!(ear.pcm.slots(), RATE as usize);
        assert_eq!(hear(&mut ear, 48_001)[47_999], 0.5);
    }
}
