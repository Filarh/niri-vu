//! Automatic contrast for spectrum displays, per band, like a real analyzer's: each band is shown
//! relative to its own recent range, so that every band swells on its own peaks, the highs as much
//! as the bass, whatever the balance and loudness of the music. A band's recent loudness still
//! scales it, so quiet passages stay subtle.

use super::spectrum::ALL;

/// Release of a band's tracked top, in seconds: slow, so that a quieter passage after a loud one
/// shows as quieter for a while.
const TOP_RELEASE: f64 = 1.5;

/// Time constant of a band's tracked floor, in seconds.
const FLOOR_TIME: f64 = 2.;

pub struct Contrast {
    top: [f64; ALL],
    floor: [f64; ALL],
    top_release: f64,
    floor_coefficient: f64,
}

impl Contrast {
    pub fn new(dt: f64) -> Self {
        Self {
            top: [0.; ALL],
            floor: [0.; ALL],
            top_release: 1. - (-dt / TOP_RELEASE).exp(),
            floor_coefficient: 1. - (-dt / FLOOR_TIME).exp(),
        }
    }

    /// Tracks the range of every band.
    pub fn update(&mut self, levels: &[f64; ALL]) {
        for (band, &level) in levels.iter().enumerate() {
            let top = &mut self.top[band];
            if level > *top {
                *top = level;
            } else {
                *top += (level - *top) * self.top_release;
            }
            self.floor[band] += (level - self.floor[band]) * self.floor_coefficient;
        }
    }

    /// A band level shown with contrast, in [0, 1].
    pub fn apply(&self, band: usize, level: f64) -> f64 {
        let floor = self.floor[band] * 0.9;
        let span = (self.top[band] - floor).max(0.08);
        let x = ((level - floor) / span).clamp(0., 1.);
        // The band's loudness: a quiet band doesn't swell to the full size.
        let loudness = smoothstep(0.05, 0.4, self.top[band]);
        x.powf(1.4) * loudness
    }

    /// Like `apply()`, but with a body of its own: the level itself, squared and weighted by
    /// `body`, so that a band between its peaks still shows, thinner.
    pub fn apply_with_body(&self, band: usize, level: f64, body: f64) -> f64 {
        self.apply(band, level).max(level * level * body)
    }
}

fn smoothstep(a: f64, b: f64, x: f64) -> f64 {
    let t = ((x - a) / (b - a)).clamp(0., 1.);
    t * t * (3. - 2. * t)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds a band alternating between two levels, like beats.
    fn beats(contrast: &mut Contrast, band: usize, low: f64, high: f64) {
        for i in 0..600 {
            let mut levels = [0.; ALL];
            levels[band] = if i % 30 < 5 { high } else { low };
            contrast.update(&levels);
        }
    }

    #[test]
    fn every_band_swells_on_its_own_peaks() {
        let mut contrast = Contrast::new(1. / 60.);
        // Loud bass and quiet highs, both with beats.
        for i in 0..600 {
            let mut levels = [0.; ALL];
            let hit = i % 30 < 5;
            levels[0] = if hit { 0.95 } else { 0.7 };
            levels[11] = if hit { 0.5 } else { 0.3 };
            contrast.update(&levels);
        }
        assert!(contrast.apply(0, 0.95) > 0.9);
        assert!(contrast.apply(11, 0.5) > 0.7, "{}", contrast.apply(11, 0.5));
        assert!(contrast.apply(11, 0.3) < contrast.apply(11, 0.5) * 0.5);
    }

    #[test]
    fn a_body_keeps_bands_visible_between_peaks() {
        let mut contrast = Contrast::new(1. / 60.);
        beats(&mut contrast, 3, 0.6, 0.9);
        let between = contrast.apply_with_body(3, 0.6, 0.6);
        assert!(between > 0.2 && between < 0.6, "{between}");
        assert!(contrast.apply_with_body(3, 0.9, 0.6) > 0.9);
        assert_eq!(contrast.apply_with_body(3, 0., 0.6), 0.);
    }

    #[test]
    fn quiet_bands_stay_subtle_and_silence_shows_nothing() {
        let mut contrast = Contrast::new(1. / 60.);
        beats(&mut contrast, 5, 0.1, 0.2);
        assert!(contrast.apply(5, 0.2) < 0.5);
        assert_eq!(contrast.apply(5, 0.), 0.);
        // A band that never played shows nothing.
        assert_eq!(contrast.apply(6, 0.3), 0.);
    }
}
