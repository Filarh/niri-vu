//! Automatic contrast for spectrum displays, like a real analyzer's: band levels are shown
//! relative to the current spread of the bands, so that the loudest bands swell to the full size
//! and quieter ones stay small whatever the overall loudness of the music, while overall loudness
//! still scales the whole display so that quiet passages stay subtle.

/// Release of the tracked top, in seconds: slow, so that a quieter passage after a loud one shows
/// as quieter for a while.
const TOP_RELEASE: f64 = 1.5;

/// Time constant of the tracked floor, in seconds.
const FLOOR_TIME: f64 = 2.;

pub struct Contrast {
    top: f64,
    floor: f64,
    top_release: f64,
    floor_coefficient: f64,
}

impl Contrast {
    pub fn new(dt: f64) -> Self {
        Self {
            top: 0.,
            floor: 0.,
            top_release: 1. - (-dt / TOP_RELEASE).exp(),
            floor_coefficient: 1. - (-dt / FLOOR_TIME).exp(),
        }
    }

    /// Tracks the spread of the current band levels.
    pub fn update(&mut self, levels: &[f64]) {
        let max = levels.iter().copied().fold(0., f64::max);
        let mean = levels.iter().sum::<f64>() / levels.len().max(1) as f64;
        if max > self.top {
            self.top = max;
        } else {
            self.top += (max - self.top) * self.top_release;
        }
        self.floor += (mean - self.floor) * self.floor_coefficient;
    }

    /// A band level shown with contrast, but with a body of its own: the level itself, squared
    /// and weighted by `body`, so that bands below the others still show, thinner.
    pub fn apply_with_body(&self, level: f64, body: f64) -> f64 {
        self.apply(level).max(level * level * body)
    }

    /// A band level shown with contrast, in [0, 1].
    pub fn apply(&self, level: f64) -> f64 {
        let floor = self.floor * 0.9;
        let span = (self.top - floor).max(0.08);
        let x = ((level - floor) / span).clamp(0., 1.);
        // Overall loudness: a quiet passage doesn't swell to the full size.
        let loudness = smoothstep(0.05, 0.4, self.top);
        x.powf(1.4) * loudness
    }
}

fn smoothstep(a: f64, b: f64, x: f64) -> f64 {
    let t = ((x - a) / (b - a)).clamp(0., 1.);
    t * t * (3. - 2. * t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compressed_levels_spread_out() {
        let mut contrast = Contrast::new(1. / 60.);
        // Music whose bands all sit between 0.6 and 0.9.
        let levels = [0.6, 0.7, 0.8, 0.9];
        for _ in 0..600 {
            contrast.update(&levels);
        }
        let low = contrast.apply(0.6);
        let high = contrast.apply(0.9);
        assert!(high > 0.95, "{high}");
        assert!(low < 0.35, "{low}");
    }

    #[test]
    fn a_body_keeps_quieter_bands_visible() {
        let mut contrast = Contrast::new(1. / 60.);
        for _ in 0..600 {
            contrast.update(&[0.6, 0.9]);
        }
        let quiet = contrast.apply_with_body(0.6, 0.6);
        assert!(quiet > 0.2 && quiet < 0.5, "{quiet}");
        assert!(contrast.apply_with_body(0.9, 0.6) > 0.95);
        assert_eq!(contrast.apply_with_body(0., 0.6), 0.);
    }

    #[test]
    fn quiet_music_stays_subtle_and_silence_shows_nothing() {
        let mut contrast = Contrast::new(1. / 60.);
        for _ in 0..600 {
            contrast.update(&[0.1, 0.2]);
        }
        assert!(contrast.apply(0.2) < 0.5);
        assert_eq!(contrast.apply(0.), 0.);
    }
}
