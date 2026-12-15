//! Spectrum analysis of a monitored stream, on the PipeWire data thread.
//!
//! Every hop of samples, each channel's latest window goes through a real FFT and its power is
//! summed into a few log-spaced bands. The data thread publishes the highest band amplitudes
//! through atomics; the main loop reads and resets them once per tick. Everything is allocated
//! up front, so the data thread never allocates.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use realfft::num_complex::Complex;
use realfft::{RealFftPlanner, RealToComplex};

/// Sample rate the monitors ask for.
pub const RATE: u32 = 48_000;

/// Bands per channel, from bass to highs.
pub const BANDS: usize = 12;

/// Channels analyzed: left and right.
pub const CHANNELS: usize = 2;

/// FFT window length: 21 ms at 48 kHz.
const FFT_LEN: usize = 1024;

/// Samples between analyses: an analysis about every 11 ms.
const HOP: usize = 512;

/// Lowest and highest band edges in Hz.
const LOWEST: f32 = 40.;
const HIGHEST: f32 = 16_000.;

/// Band amplitudes shared between the data thread and the main loop.
pub struct Bands {
    /// Highest amplitude of each band since the last read, as `f32` bits: left channel bands from
    /// bass to highs, then right channel bands.
    amplitudes: [AtomicU32; BANDS * CHANNELS],
}

impl Bands {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            amplitudes: std::array::from_fn(|_| AtomicU32::new(0)),
        })
    }

    /// Takes the highest amplitudes since the last call. An amplitude of 1 is a full-scale sine.
    pub fn take(&self) -> [f32; BANDS * CHANNELS] {
        std::array::from_fn(|i| f32::from_bits(self.amplitudes[i].swap(0, Ordering::Relaxed)))
    }
}

pub struct Analyzer {
    fft: Arc<dyn RealToComplex<f32>>,
    window: Vec<f32>,
    history: [Vec<f32>; CHANNELS],
    write: usize,
    pending: usize,
    input: Vec<f32>,
    output: Vec<Complex<f32>>,
    scratch: Vec<Complex<f32>>,
    /// FFT bin ranges of the bands.
    ranges: [(usize, usize); BANDS],
    bands: Arc<Bands>,
}

impl Analyzer {
    pub fn new(bands: Arc<Bands>) -> Self {
        let fft = RealFftPlanner::<f32>::new().plan_fft_forward(FFT_LEN);
        let input = fft.make_input_vec();
        let output = fft.make_output_vec();
        let scratch = fft.make_scratch_vec();

        // Hann window.
        let window = (0..FFT_LEN)
            .map(|i| {
                let x = std::f32::consts::PI * i as f32 / FFT_LEN as f32;
                x.sin() * x.sin()
            })
            .collect();

        // Log-spaced bands, each at least one bin wide.
        let bin = RATE as f32 / FFT_LEN as f32;
        let mut ranges = [(0, 0); BANDS];
        let mut start = 1;
        for (i, range) in ranges.iter_mut().enumerate() {
            let edge = LOWEST * (HIGHEST / LOWEST).powf((i + 1) as f32 / BANDS as f32);
            let end = ((edge / bin).round() as usize)
                .max(start + 1)
                .min(FFT_LEN / 2);
            *range = (start, end);
            start = end;
        }

        Self {
            fft,
            window,
            history: std::array::from_fn(|_| vec![0.; FFT_LEN]),
            write: 0,
            pending: 0,
            input,
            output,
            scratch,
            ranges,
            bands,
        }
    }

    /// Feeds interleaved stereo samples.
    pub fn push(&mut self, samples: &[f32]) {
        for frame in samples.chunks_exact(CHANNELS) {
            for (history, sample) in self.history.iter_mut().zip(frame) {
                history[self.write] = *sample;
            }
            self.write = (self.write + 1) % FFT_LEN;
            self.pending += 1;
            if self.pending >= HOP {
                self.pending = 0;
                self.analyze();
            }
        }
    }

    fn analyze(&mut self) {
        // A full-scale sine has a peak bin of N/4 with a Hann window, whose main lobe holds 1.5
        // times the power of that bin.
        let norm = 1. / (1.5 * (FFT_LEN as f32 / 4.).powi(2));

        for channel in 0..CHANNELS {
            let history = &self.history[channel];
            // Oldest sample first.
            for (i, input) in self.input.iter_mut().enumerate() {
                *input = history[(self.write + i) % FFT_LEN] * self.window[i];
            }
            if self
                .fft
                .process_with_scratch(&mut self.input, &mut self.output, &mut self.scratch)
                .is_err()
            {
                return;
            }

            for (band, (start, end)) in self.ranges.iter().enumerate() {
                let power: f32 = self.output[*start..*end].iter().map(|c| c.norm_sqr()).sum();
                let amplitude = (power * norm).sqrt();
                // Bits of non-negative floats order like the floats themselves.
                self.bands.amplitudes[channel * BANDS + band]
                    .fetch_max(amplitude.to_bits(), Ordering::Relaxed);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f32, amplitude: f32, frames: usize) -> Vec<f32> {
        (0..frames)
            .flat_map(|i| {
                let x =
                    amplitude * (2. * std::f32::consts::PI * freq * i as f32 / RATE as f32).sin();
                [x, x]
            })
            .collect()
    }

    #[test]
    fn full_scale_sine_reads_about_one_in_its_band() {
        let bands = Bands::new();
        let mut analyzer = Analyzer::new(bands.clone());
        analyzer.push(&sine(1000., 1., 4096));
        let amplitudes = bands.take();

        let (loudest, amplitude) = amplitudes[..BANDS]
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .unwrap();
        let (start, end) = analyzer.ranges[loudest];
        let bin = RATE as f32 / FFT_LEN as f32;
        assert!((start as f32 * bin..end as f32 * bin).contains(&1000.));
        assert!((0.8..1.2).contains(amplitude), "{amplitude}");
        // Both channels carry the same sine.
        assert_eq!(amplitudes[loudest], amplitudes[BANDS + loudest]);
    }

    #[test]
    fn bass_and_highs_land_in_the_outer_bands() {
        let bands = Bands::new();
        let mut analyzer = Analyzer::new(bands.clone());
        analyzer.push(&sine(60., 0.5, 4096));
        let low = bands.take();
        analyzer.push(&sine(12_000., 0.5, 4096));
        let high = bands.take();

        let loudest = |a: &[f32]| {
            a.iter()
                .enumerate()
                .max_by(|x, y| x.1.total_cmp(y.1))
                .unwrap()
                .0
        };
        assert!(loudest(&low[..BANDS]) <= 1);
        assert!(loudest(&high[..BANDS]) >= BANDS - 2);
    }

    #[test]
    fn bands_are_contiguous() {
        let analyzer = Analyzer::new(Bands::new());
        for pair in analyzer.ranges.windows(2) {
            assert_eq!(pair[0].1, pair[1].0);
            assert!(pair[0].0 < pair[0].1);
        }
    }
}
