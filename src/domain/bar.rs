//! The meter behind the bar: the spectrum as ink blots along it, with droplets splashed on
//! onsets. Pure and resolution-independent: positions are fractions of the bar.

use super::contrast::Contrast;
use super::rng::Rng;
use super::spectrum::{ALL, BANDS};

/// Most droplets alive at once.
pub const MAX_DROPLETS: usize = 32;

/// Time constants of the blot envelopes, in seconds.
const RELEASE: f64 = 0.16;
const SLOW: f64 = 0.2;

/// How far a band must jump above its slow envelope to splash droplets.
const ONSET: f64 = 0.12;

/// How long a droplet lives, in seconds.
const DROPLET_LIFE: f64 = 0.4;

/// Blot levels below this count as dry.
const DRY: f64 = 0.005;

/// A droplet of ink, in fractions of the bar's width and height.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Droplet {
    pub x: f32,
    pub y: f32,
    /// Radius in fractions of the bar's height.
    pub radius: f32,
    pub alpha: f32,
}

/// What the bar shows.
#[derive(Clone, Debug, PartialEq)]
pub struct BarFrame {
    /// Size of each band's blot in [0, 1], laid out like `blot_x()`.
    pub blots: [f32; ALL],
    pub droplets: [Droplet; MAX_DROPLETS],
    pub droplet_count: usize,
}

impl BarFrame {
    pub const DRY: Self = Self {
        blots: [0.; ALL],
        droplets: [Droplet {
            x: 0.,
            y: 0.,
            radius: 0.,
            alpha: 0.,
        }; MAX_DROPLETS],
        droplet_count: 0,
    };

    pub fn droplets(&self) -> &[Droplet] {
        &self.droplets[..self.droplet_count]
    }

    pub fn is_dry(&self) -> bool {
        self.droplet_count == 0 && self.blots.iter().all(|b| *b == 0.)
    }
}

/// Horizontal center of a band's blot, as a fraction of the bar: the bass in the middle, the
/// highs towards the ends, the left channel on the left.
pub fn blot_x(band: usize) -> f32 {
    let along = 0.5 * ((band % BANDS) as f32 + 0.5) / BANDS as f32;
    if band < BANDS {
        0.5 - along
    } else {
        0.5 + along
    }
}

#[derive(Clone, Copy)]
struct Splash {
    x: f32,
    y: f32,
    radius: f32,
    age: f64,
}

pub struct BarMeter {
    fast: [f64; ALL],
    slow: [f64; ALL],
    splashes: [Option<Splash>; MAX_DROPLETS],
    next_splash: usize,
    release: f64,
    slow_coefficient: f64,
    dt: f64,
    contrast: Contrast,
}

impl BarMeter {
    pub fn new(dt: f64) -> Self {
        Self {
            fast: [0.; ALL],
            slow: [0.; ALL],
            splashes: [None; MAX_DROPLETS],
            next_splash: 0,
            release: 1. - (-dt / RELEASE).exp(),
            slow_coefficient: 1. - (-dt / SLOW).exp(),
            dt,
            contrast: Contrast::new(dt),
        }
    }

    /// Advances by one tick towards the band levels of everything playing.
    pub fn step(&mut self, bands: &[f64; ALL], rng: &mut Rng) {
        for band in 0..ALL {
            let fast = &mut self.fast[band];
            if bands[band] >= *fast {
                *fast = bands[band];
            } else {
                *fast += (bands[band] - *fast) * self.release;
            }
            let fast = *fast;
            let onset = fast - self.slow[band];
            self.slow[band] += (fast - self.slow[band]) * self.slow_coefficient;

            if onset > ONSET {
                // Splash a few droplets around the blot.
                let count = (1 + (onset * 8.) as usize).min(4);
                let spread = 1. / BANDS as f32;
                for _ in 0..count {
                    let splash = Splash {
                        x: blot_x(band) + (rng.next() as f32 - 0.5) * spread,
                        y: rng.next() as f32,
                        radius: 0.05 + rng.next() as f32 * (0.06 + 0.12 * onset as f32),
                        age: 0.,
                    };
                    self.add_splash(splash);
                }
            }
        }

        self.contrast.update(&self.fast);

        for slot in &mut self.splashes {
            if let Some(splash) = slot {
                splash.age += self.dt;
                if splash.age >= DROPLET_LIFE {
                    *slot = None;
                }
            }
        }
    }

    fn add_splash(&mut self, splash: Splash) {
        let slot = self
            .splashes
            .iter()
            .position(Option::is_none)
            .unwrap_or_else(|| {
                let oldest = self.next_splash;
                self.next_splash = (self.next_splash + 1) % MAX_DROPLETS;
                oldest
            });
        self.splashes[slot] = Some(splash);
    }

    pub fn frame(&self) -> BarFrame {
        let mut frame = BarFrame::DRY;
        for (band, (blot, fast)) in frame.blots.iter_mut().zip(self.fast).enumerate() {
            // Contrast: every band swells on its own peaks.
            if fast >= DRY {
                *blot = self.contrast.apply_with_body(band, fast, 0.3) as f32;
            }
        }
        for splash in self.splashes.iter().flatten() {
            let t = (splash.age / DROPLET_LIFE) as f32;
            frame.droplets[frame.droplet_count] = Droplet {
                x: splash.x,
                y: splash.y,
                radius: splash.radius * (1. + 0.6 * t),
                alpha: 1. - t,
            };
            frame.droplet_count += 1;
        }
        frame
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bass_sits_in_the_middle_and_highs_at_the_ends() {
        assert!((blot_x(0) - 0.5).abs() < 0.05);
        assert!(blot_x(BANDS - 1) < 0.05);
        assert!((blot_x(BANDS) - 0.5).abs() < 0.05);
        assert!(blot_x(ALL - 1) > 0.95);
    }

    #[test]
    fn a_hit_splashes_and_silence_dries() {
        let mut rng = Rng::new(5);
        let mut meter = BarMeter::new(1. / 60.);
        let mut bands = [0.; ALL];
        bands[BANDS] = 1.;
        meter.step(&bands, &mut rng);
        let frame = meter.frame();
        assert!(frame.droplet_count > 0);
        assert_eq!(frame.blots[BANDS], 1.);

        for _ in 0..120 {
            meter.step(&[0.; ALL], &mut rng);
        }
        assert!(meter.frame().is_dry());
    }
}
