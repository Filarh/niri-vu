//! The meter behind the bar: the spectrum as ink blots along it, with droplets splashed on
//! onsets. Pure and resolution-independent: positions are fractions of the bar.

use super::contrast::Contrast;
use super::rng::Rng;
use super::spectrum::{ALL, BANDS};

/// Most droplets alive at once.
pub const MAX_DROPLETS: usize = 32;

/// Time constants of the blot envelopes, in seconds.
const RELEASE: f64 = 0.16;
const PRESSURE: f64 = 0.026;
const TILT: f64 = 0.085;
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
    /// Signed brush tilt per band, eased towards a fresh angle on hits.
    pub tilt: [f32; ALL],
    pub droplets: [Droplet; MAX_DROPLETS],
    pub droplet_count: usize,
}

impl BarFrame {
    pub const DRY: Self = Self {
        blots: [0.; ALL],
        tilt: [0.; ALL],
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

/// Point where a loaded brush touches the paper and where splashes originate.
/// The base position stays put between hits. Both the meter and renderer
/// apply the same tilt to it so droplets detach from the painted mark.
#[derive(Clone, Copy)]
pub struct BrushAnchor {
    pub x: f32,
    pub y: f32,
    pub dir: f32,
}

impl BrushAnchor {
    pub fn new(band: usize) -> Self {
        let mut rng = Rng::new(157 + band as u64);
        let x = blot_x(band) + (rng.next() as f32 - 0.5) * 0.45 / ALL as f32;
        let y = 0.24 + 0.52 * rng.next() as f32;
        // Let the two bass strokes fan away from the clock.
        let dir = match band {
            0 => -1.,
            BANDS => 1.,
            _ if rng.next() > 0.5 => 1.,
            _ => -1.,
        };
        Self { x, y, dir }
    }

    pub fn tilted(self, tilt: f32) -> Self {
        Self {
            x: self.x + tilt * 0.22 / ALL as f32,
            y: self.y + tilt * 0.14,
            dir: self.dir,
        }
    }
}

#[derive(Clone, Copy)]
struct Splash {
    x: f32,
    y: f32,
    dx: f32,
    dy: f32,
    radius: f32,
    age: f64,
}

pub struct BarMeter {
    fast: [f64; ALL],
    slow: [f64; ALL],
    pressure: [f64; ALL],
    tilt: [f32; ALL],
    target_tilt: [f32; ALL],
    cooldown: [f64; ALL],
    splashes: [Option<Splash>; MAX_DROPLETS],
    release: f64,
    slow_coefficient: f64,
    pressure_coefficient: f64,
    tilt_coefficient: f32,
    dt: f64,
    contrast: Contrast,
}

impl BarMeter {
    pub fn new(dt: f64) -> Self {
        Self {
            fast: [0.; ALL],
            slow: [0.; ALL],
            pressure: [0.; ALL],
            tilt: [0.; ALL],
            target_tilt: [0.; ALL],
            cooldown: [0.; ALL],
            splashes: [None; MAX_DROPLETS],
            release: 1. - (-dt / RELEASE).exp(),
            slow_coefficient: 1. - (-dt / SLOW).exp(),
            pressure_coefficient: 1. - (-dt / PRESSURE).exp(),
            tilt_coefficient: (1. - (-dt / TILT).exp()) as f32,
            dt,
            contrast: Contrast::new(dt),
        }
    }

    /// Advances by one tick towards the band levels of everything playing.
    pub fn step(&mut self, bands: &[f64; ALL], rng: &mut Rng) {
        for slot in &mut self.splashes {
            if let Some(splash) = slot {
                splash.age += self.dt;
                if splash.age >= DROPLET_LIFE {
                    *slot = None;
                }
            }
        }

        // A broadband attack can light up all 24 bands. Only the strongest
        // new accent per channel throws ink, and sustained notes never retrigger.
        let mut accents = [(0, 0.); ALL / BANDS];
        for (band, &input) in bands.iter().enumerate() {
            let rise = input - self.fast[band];
            let fast = if rise >= 0. {
                input
            } else {
                self.fast[band] + rise * self.release
            };
            self.fast[band] = fast;
            let onset = fast - self.slow[band];
            self.slow[band] += onset * self.slow_coefficient;
            self.cooldown[band] = (self.cooldown[band] - self.dt).max(0.);
            if rise > 0.035 && onset > ONSET && self.cooldown[band] == 0. {
                let accent = &mut accents[band / BANDS];
                if onset > accent.1 {
                    *accent = (band, onset);
                }
                self.target_tilt[band] = rng.next() as f32 * 2. - 1.;
                self.cooldown[band] = 0.12;
            }
            self.tilt[band] += (self.target_tilt[band] - self.tilt[band]) * self.tilt_coefficient;
        }
        for (band, onset) in accents {
            if onset > 0. {
                self.splash(band, onset as f32, rng);
            }
        }

        // Keep the envelope's instant attack for detecting hits. Ease the
        // visible pigment into the paper over the first few display ticks.
        self.contrast.update(&self.fast);
        for (band, pressure) in self.pressure.iter_mut().enumerate() {
            let level = self.fast[band];
            let target = self.contrast.apply_with_body(band, level, 0.38) * (0.65 + level * 0.35);
            *pressure += (target - *pressure) * self.pressure_coefficient;
        }
    }

    fn splash(&mut self, band: usize, onset: f32, rng: &mut Rng) {
        let root = BrushAnchor::new(band).tilted(self.tilt[band]);
        let count = if onset > 0.3 { 3 } else { 2 };
        let dy = if root.y < 0.5 { 1. } else { -1. };
        for slot in self.splashes.iter_mut().filter(|s| s.is_none()).take(count) {
            *slot = Some(Splash {
                x: root.x,
                y: root.y,
                dx: -root.dir * (0.35 + rng.next() as f32 * 0.82) / ALL as f32,
                dy: dy * (rng.next() as f32 - 0.25) * 0.88,
                radius: 0.034 + rng.next() as f32 * (0.034 + 0.021 * onset),
                age: 0.,
            });
        }
    }

    pub fn frame(&self) -> BarFrame {
        let mut frame = BarFrame::DRY;
        for (band, &pressure) in self.pressure.iter().enumerate() {
            if pressure >= DRY {
                frame.blots[band] = pressure as f32;
                frame.tilt[band] = self.tilt[band];
            }
        }
        for splash in self.splashes.iter().flatten() {
            let t = (splash.age / DROPLET_LIFE) as f32;
            let travel = t * (2. - t);
            frame.droplets[frame.droplet_count] = Droplet {
                x: splash.x + splash.dx * travel,
                y: splash.y + splash.dy * travel - 0.45 * t * (1. - t),
                radius: splash.radius * (1. - 0.3 * t),
                alpha: 1. - t * t,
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
        assert!((0.3..0.7).contains(&frame.blots[BANDS]));

        for _ in 0..120 {
            meter.step(&[0.; ALL], &mut rng);
        }
        assert!(meter.frame().is_dry());
    }

    #[test]
    fn a_sustained_note_settles_after_one_splash() {
        let mut meter = BarMeter::new(1. / 60.);
        let mut rng = Rng::new(41);
        let bands = [1.; ALL];
        meter.step(&bands, &mut rng);
        let hit = meter.frame();
        // At most one group of three droplets per stereo channel, even on a broadband hit.
        assert!((1..=6).contains(&hit.droplet_count));
        for _ in 0..6 {
            meter.step(&bands, &mut rng);
        }
        let flying = meter.frame();
        assert!(flying.blots[0] > 0.95);
        assert_eq!(hit.droplet_count, flying.droplet_count);
        for (start, now) in hit.droplets().iter().zip(flying.droplets()) {
            assert_ne!(now.x, start.x);
            assert!(now.radius < start.radius);
            assert!(now.alpha < start.alpha);
        }

        for _ in 0..60 {
            meter.step(&bands, &mut rng);
        }
        let settled = meter.frame();
        assert!(settled.droplets().is_empty());
        for _ in 0..60 {
            meter.step(&bands, &mut rng);
        }
        let held = meter.frame();
        assert!(held.droplets().is_empty());
        assert_eq!(settled.blots, held.blots);
        assert!(settled
            .tilt
            .iter()
            .zip(held.tilt)
            .all(|(a, b)| (a - b).abs() < 1e-5));
    }

    #[test]
    fn another_hit_changes_the_stroke_and_leaves_other_bands_dry() {
        let mut meter = BarMeter::new(1. / 60.);
        let mut rng = Rng::new(12);
        let mut bands = [0.; ALL];
        bands[5] = 0.85;
        meter.step(&bands, &mut rng);
        for _ in 0..60 {
            meter.step(&[0.; ALL], &mut rng);
        }
        let first = meter.tilt[5];
        for _ in 0..6 {
            meter.step(&bands, &mut rng);
        }
        let frame = meter.frame();
        assert_ne!(first, frame.tilt[5]);
        assert!(frame.blots[5] > 0.8);
        assert!(frame
            .blots
            .iter()
            .enumerate()
            .all(|(i, &x)| i == 5 || x == 0.));
    }
}
