//! Spectrum analysis: a pure function of the samples fed in.
//!
//! Every hop of samples, each channel's latest window goes through a real FFT and its power is
//! summed into a few log-spaced bands. Everything is allocated up front, so feeding samples never
//! allocates, which lets it run on an audio thread.

use std::sync::Arc;

use realfft::num_complex::Complex;
use realfft::{RealFftPlanner, RealToComplex};

/// Sample rate the analysis expects.
pub const RATE: u32 = 48_000;

/// Bands per channel, from bass to highs.
pub const BANDS: usize = 12;

/// Channels analyzed: left and right.
pub const CHANNELS: usize = 2;

/// All bands: the left channel's from bass to highs, then the right channel's.
pub const ALL: usize = BANDS * CHANNELS;

/// FFT window length: 21 ms at 48 kHz.
const FFT_LEN: usize = 1024;

/// Samples between analyses: an analysis about every 11 ms.
const HOP: usize = 512;

/// Lowest and highest band edges in Hz.
const LOWEST: f32 = 40.;
const HIGHEST: f32 = 16_000.;

/// Band amplitudes: 1 is a full-scale sine.
pub type Amplitudes = [f32; ALL];

pub struct Analyzer {
    fft: Arc<dyn RealToComplex<f32>>,
    window: Vec<f32>,
    /// The latest window of every channel as a ring written twice, `FFT_LEN` apart, so that the
    /// window is always in one piece, starting at `write`.
    history: [Vec<f32>; CHANNELS],
    write: usize,
    pending: usize,
    input: Vec<f32>,
    output: Vec<Complex<f32>>,
    scratch: Vec<Complex<f32>>,
    /// FFT bin ranges of the bands.
    ranges: [(usize, usize); BANDS],
    amplitudes: Amplitudes,
    /// Samples of digital silence in a row: once the whole window is silent, there is nothing to
    /// analyze until sound comes back.
    silent_run: usize,
}

impl Default for Analyzer {
    fn default() -> Self {
        Self::new()
    }
}

impl Analyzer {
    pub fn new() -> Self {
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
            history: std::array::from_fn(|_| vec![0.; 2 * FFT_LEN]),
            write: 0,
            pending: 0,
            input,
            output,
            scratch,
            ranges,
            amplitudes: [0.; ALL],
            silent_run: 0,
        }
    }

    /// Feeds interleaved stereo samples, calling `on_bands` with the band amplitudes of every
    /// analysis they complete.
    pub fn push(&mut self, samples: &[f32], mut on_bands: impl FnMut(&Amplitudes)) {
        // Paused players often keep sending zeros: skip them once the window is all zeros.
        if samples.iter().all(|s| *s == 0.) {
            if self.silent_run >= FFT_LEN {
                return;
            }
            self.silent_run += samples.len() / CHANNELS;
        } else {
            self.silent_run = 0;
        }

        let mut samples = samples;
        while samples.len() >= CHANNELS {
            // Up to the next analysis or the end of the ring.
            let len = (samples.len() / CHANNELS)
                .min(HOP - self.pending)
                .min(FFT_LEN - self.write);
            let (run, rest) = samples.split_at(len * CHANNELS);
            samples = rest;
            for (channel, history) in self.history.iter_mut().enumerate() {
                let (first, second) = history.split_at_mut(FFT_LEN);
                let range = self.write..self.write + len;
                let copies = first[range.clone()].iter_mut().zip(&mut second[range]);
                for ((a, b), frame) in copies.zip(run.chunks_exact(CHANNELS)) {
                    *a = frame[channel];
                    *b = frame[channel];
                }
            }
            self.write = (self.write + len) % FFT_LEN;
            self.pending += len;
            if self.pending >= HOP {
                self.pending = 0;
                if self.analyze() {
                    on_bands(&self.amplitudes);
                }
            }
        }
    }

    fn analyze(&mut self) -> bool {
        // A full-scale sine has a peak bin of N/4 with a Hann window, whose main lobe holds 1.5
        // times the power of that bin.
        let norm = 1. / (1.5 * (FFT_LEN as f32 / 4.).powi(2));

        for channel in 0..CHANNELS {
            // Oldest sample first.
            let history = &self.history[channel][self.write..];
            for ((input, sample), weight) in self.input.iter_mut().zip(history).zip(&self.window) {
                *input = sample * weight;
            }
            if self
                .fft
                .process_with_scratch(&mut self.input, &mut self.output, &mut self.scratch)
                .is_err()
            {
                return false;
            }

            for (band, (start, end)) in self.ranges.iter().enumerate() {
                let power: f32 = self.output[*start..*end].iter().map(|c| c.norm_sqr()).sum();
                self.amplitudes[channel * BANDS + band] = (power * norm).sqrt();
            }
        }
        true
    }
}

/// Maps a peak sample value to a level in [0, 1] on a dB scale from `floor_db` to 0 dBFS.
pub fn peak_to_level(peak: f32, floor_db: f64) -> f64 {
    if peak.is_nan() || peak <= 0. {
        return 0.;
    }
    let db = 20. * f64::from(peak).log10();
    ((db - floor_db) / -floor_db).clamp(0., 1.)
}

/// Maps a band amplitude to a level in [0, 1] on a dB scale. Bands hold less than the whole
/// signal, so their scale sits lower than the peak level's, and the higher bands, which carry
/// less energy in most music, get a little boost.
pub fn band_to_level(amplitude: f32, band: usize, floor_db: f64) -> f64 {
    if amplitude.is_nan() || amplitude <= 0. {
        return 0.;
    }
    let tilt = 1.5 * ((band % BANDS) as f64 - 4.).max(0.);
    let db = 20. * f64::from(amplitude).log10() + tilt;
    let floor = floor_db - 5.;
    let top = -10.;
    ((db - floor) / (top - floor)).clamp(0., 1.)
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

    /// The loudest amplitudes seen while feeding samples.
    fn loudest(analyzer: &mut Analyzer, samples: &[f32]) -> Amplitudes {
        let mut max = [0f32; ALL];
        analyzer.push(samples, |bands| {
            for (m, b) in max.iter_mut().zip(bands) {
                *m = m.max(*b);
            }
        });
        max
    }

    fn argmax(a: &[f32]) -> usize {
        a.iter()
            .enumerate()
            .max_by(|x, y| x.1.total_cmp(y.1))
            .unwrap()
            .0
    }

    #[test]
    fn full_scale_sine_reads_about_one_in_its_band() {
        let mut analyzer = Analyzer::new();
        let amplitudes = loudest(&mut analyzer, &sine(1000., 1., 4096));

        let band = argmax(&amplitudes[..BANDS]);
        let (start, end) = analyzer.ranges[band];
        let bin = RATE as f32 / FFT_LEN as f32;
        assert!((start as f32 * bin..end as f32 * bin).contains(&1000.));
        assert!(
            (0.8..1.2).contains(&amplitudes[band]),
            "{}",
            amplitudes[band]
        );
        // Both channels carry the same sine.
        assert_eq!(amplitudes[band], amplitudes[BANDS + band]);
    }

    #[test]
    fn bass_and_highs_land_in_the_outer_bands() {
        let mut analyzer = Analyzer::new();
        let low = loudest(&mut analyzer, &sine(60., 0.5, 4096));
        let high = loudest(&mut analyzer, &sine(12_000., 0.5, 4096));
        assert!(argmax(&low[..BANDS]) <= 1);
        assert!(argmax(&high[..BANDS]) >= BANDS - 2);
    }

    #[test]
    fn bands_are_contiguous() {
        let analyzer = Analyzer::new();
        for pair in analyzer.ranges.windows(2) {
            assert_eq!(pair[0].1, pair[1].0);
            assert!(pair[0].0 < pair[0].1);
        }
    }

    #[test]
    fn silence_reads_zero() {
        let mut analyzer = Analyzer::new();
        let amplitudes = loudest(&mut analyzer, &vec![0.; 8192]);
        assert!(amplitudes.iter().all(|a| *a == 0.));
    }

    #[test]
    fn digital_silence_stops_analyzing_once_the_window_is_clear() {
        let mut analyzer = Analyzer::new();
        loudest(&mut analyzer, &sine(1000., 0.5, 4096));
        let mut analyses = 0;
        // The first window's worth of zeros still flushes the sound out.
        analyzer.push(&vec![0.; FFT_LEN * CHANNELS], |_| analyses += 1);
        assert!(analyses > 0);
        let mut later = 0;
        analyzer.push(&vec![0.; 8 * FFT_LEN * CHANNELS], |_| later += 1);
        assert_eq!(later, 0);
        // Sound comes back.
        let back = loudest(&mut analyzer, &sine(1000., 0.5, 4096));
        assert!(back.iter().any(|a| *a > 0.1));
    }

    #[test]
    fn levels_follow_the_db_scale() {
        assert_eq!(peak_to_level(1., -45.), 1.);
        assert!((peak_to_level(10f32.powf(-13. / 20.), -45.) - 32. / 45.).abs() < 1e-3);
        assert_eq!(peak_to_level(0., -45.), 0.);
        assert_eq!(band_to_level(0., 0, -45.), 0.);
        assert!(band_to_level(1., 0, -45.) >= 1.);
    }
}
