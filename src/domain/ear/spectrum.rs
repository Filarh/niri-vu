//! Power of the latest stretch of sound at every frequency.

use std::sync::Arc;

use realfft::num_complex::Complex;
use realfft::{RealFftPlanner, RealToComplex};

use super::low_rate::RATE;

const LEN: usize = 1024;
/// Samples between two steps.
pub const HOP: usize = 256;
pub const BINS: usize = LEN / 2;
/// Width of a bin in Hz.
pub const BIN: f32 = RATE / LEN as f32;

pub type Power = [f32; BINS];

pub struct Spectrum {
    fft: Arc<dyn RealToComplex<f32>>,
    window: Vec<f32>,
    /// The latest samples, written twice so that they're always in one piece.
    ring: Vec<f32>,
    at: usize,
    pending: usize,
    input: Vec<f32>,
    output: Vec<Complex<f32>>,
    scratch: Vec<Complex<f32>>,
    power: Power,
}

impl Spectrum {
    pub fn new() -> Self {
        let fft = RealFftPlanner::<f32>::new().plan_fft_forward(LEN);
        let window = (0..LEN)
            .map(|i| (std::f32::consts::PI * i as f32 / LEN as f32).sin().powi(2))
            // A full-scale sine peaks at 1.
            .map(|w| w * 4. / LEN as f32)
            .collect();
        Self {
            window,
            ring: vec![0.; 2 * LEN],
            at: 0,
            pending: 0,
            input: fft.make_input_vec(),
            output: fft.make_output_vec(),
            scratch: fft.make_scratch_vec(),
            power: [0.; BINS],
            fft,
        }
    }

    pub fn push(&mut self, sample: f32) -> Option<&Power> {
        self.ring[self.at] = sample;
        self.ring[self.at + LEN] = sample;
        self.at = (self.at + 1) % LEN;
        self.pending += 1;
        if self.pending < HOP {
            return None;
        }
        self.pending = 0;

        let latest = &self.ring[self.at..self.at + LEN];
        for ((x, sample), w) in self.input.iter_mut().zip(latest).zip(&self.window) {
            *x = sample * w;
        }
        self.fft
            .process_with_scratch(&mut self.input, &mut self.output, &mut self.scratch)
            .ok()?;
        for (power, c) in self.power.iter_mut().zip(&self.output) {
            *power = c.norm_sqr();
        }
        Some(&self.power)
    }
}
