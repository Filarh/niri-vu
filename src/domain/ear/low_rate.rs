//! Brings the sound down to a quarter of its rate: notes and hits are all there, for a quarter of
//! the work, and with bins narrow enough to tell the notes of a bass apart.

use std::f32::consts::PI;

const FACTOR: usize = 4;
pub const RATE: f32 = 48_000. / FACTOR as f32;

const TAPS: usize = 32;
/// Cutoff relative to the rate that comes in.
const CUTOFF: f32 = 0.105;

pub struct LowRate {
    taps: [f32; TAPS],
    /// The latest samples, written twice so that they're always in one piece.
    ring: [f32; 2 * TAPS],
    at: usize,
    phase: usize,
}

impl Default for LowRate {
    fn default() -> Self {
        // A windowed sinc.
        let mut taps: [f32; TAPS] = std::array::from_fn(|i| {
            let x = i as f32 - (TAPS as f32 - 1.) / 2.;
            let sinc = (2. * PI * CUTOFF * x).sin() / (PI * x);
            let hann = (PI * (i as f32 + 0.5) / TAPS as f32).sin().powi(2);
            sinc * hann
        });
        let sum: f32 = taps.iter().sum();
        taps.iter_mut().for_each(|tap| *tap /= sum);
        Self {
            taps,
            ring: [0.; 2 * TAPS],
            at: 0,
            phase: 0,
        }
    }
}

impl LowRate {
    pub fn push(&mut self, sample: f32) -> Option<f32> {
        self.ring[self.at] = sample;
        self.ring[self.at + TAPS] = sample;
        self.at = (self.at + 1) % TAPS;
        self.phase = (self.phase + 1) % FACTOR;
        (self.phase == 0).then(|| {
            let latest = &self.ring[self.at..self.at + TAPS];
            latest.iter().zip(&self.taps).map(|(x, tap)| x * tap).sum()
        })
    }
}
