//! The meter on a window's border: VU/PPM-like ballistics of its level, a glow profile that wraps
//! its spectrum around the window, and ink drops flung off on onsets. Pure and deterministic:
//! time, randomness and the window's size come in from the caller.

use super::contrast::Contrast;
use super::rng::Rng;
use super::spectrum::{ALL, BANDS};

/// Glow width values along the window outline.
pub const PROFILE_LEN: usize = ALL;

/// Most drops alive at once on a window, as many as niri draws.
pub const MAX_DROPS: usize = 10;

/// Levels below this count as silence.
const SILENCE: f64 = 0.005;

/// Smallest change worth sending.
const STEP: f64 = 0.01;

/// Acceleration of a falling peak mark, in levels per second squared.
const PEAK_GRAVITY: f64 = 4.;

/// How far a band must jump above its slow envelope to fling ink drops.
const ONSET: f64 = 0.12;

/// Shortest time between two flings of the same band, in seconds.
const FLING_GAP: f64 = 0.11;

/// Part of a drop's life spent pinching off the glow, before it snaps and flies.
const DROP_PINCH: f64 = 0.35;

/// Drag slowing flying drops, per second.
const DROP_DRAG: f64 = 7.;

/// Farthest a drop flies out, in logical pixels: within niri's default splatter distance.
pub const DROP_REACH: f64 = 38.;

/// Per-tick smoothing coefficients, from time constants and the tick length.
#[derive(Clone, Copy)]
pub struct Ballistics {
    pub attack: f64,
    pub release: f64,
    /// Ticks the peak mark holds; 0 hides it.
    pub hold_ticks: u32,
    pub band_release: f64,
    pub band_slow: f64,
    pub dt: f64,
}

impl Ballistics {
    /// Ballistics for ticks of `dt` seconds, with time constants in milliseconds.
    pub fn new(dt: f64, attack_ms: f64, release_ms: f64, hold_ms: f64) -> Self {
        Self {
            attack: smoothing(dt, attack_ms),
            release: smoothing(dt, release_ms),
            hold_ticks: (hold_ms / 1000. / dt).round() as u32,
            band_release: smoothing(dt, 120.),
            band_slow: smoothing(dt, 200.),
            dt,
        }
    }
}

/// Coefficient of a one-pole smoother running every `dt` seconds.
fn smoothing(dt: f64, time_constant_ms: f64) -> f64 {
    if time_constant_ms <= 0. {
        1.
    } else {
        1. - (-dt * 1000. / time_constant_ms).exp()
    }
}

/// A drop as niri takes it, with positions along the outline like the profile's.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DropShape {
    pub position: f64,
    pub distance: f64,
    pub size: f64,
    pub alpha: f64,
    pub base: f64,
    pub neck: f64,
}

/// What a window's border shows.
#[derive(Clone, Debug, PartialEq)]
pub struct BorderFrame {
    pub level: f64,
    pub peak: f64,
    /// Glow width for equal stretches of the outline from the bottom center clockwise.
    pub profile: [f64; PROFILE_LEN],
    pub drops: [DropShape; MAX_DROPS],
    pub drop_count: usize,
}

impl BorderFrame {
    pub const SILENT: Self = Self {
        level: 0.,
        peak: 0.,
        profile: [0.; PROFILE_LEN],
        drops: [DropShape {
            position: 0.,
            distance: 0.,
            size: 0.,
            alpha: 0.,
            base: 0.,
            neck: 0.,
        }; MAX_DROPS],
        drop_count: 0,
    };

    pub fn drops(&self) -> &[DropShape] {
        &self.drops[..self.drop_count]
    }

    pub fn is_silent(&self) -> bool {
        self.level == 0. && self.peak == 0. && self.drop_count == 0
    }
}

/// An ink drop flung off the glow on an onset: it pinches off the outline on a thinning neck,
/// snaps, and flies on, slowing down and fading.
#[derive(Clone, Copy)]
struct InkDrop {
    /// Where it breaks off along the outline.
    base: f64,
    /// Direction of flight from the outline's normal, in radians.
    angle: f64,
    /// Launch speed in logical pixels per second.
    speed: f64,
    size: f64,
    born: f64,
    life: f64,
}

impl InkDrop {
    fn shape(&self, time: f64, perimeter: f64) -> DropShape {
        let age = (time - self.born).max(0.);
        let t = (age / self.life).min(1.);
        let pinch_time = DROP_PINCH * self.life;
        let pinch = (age / pinch_time).min(1.);
        // While pinching off, the drop only bulges out by about its own size on a short neck
        // that stretches and thins; once it snaps, it flies, slowing down with drag.
        let bulge = self.size * (0.4 + 1.6 * pinch);
        let flight = (age - pinch_time).max(0.);
        let flown = self.speed / DROP_DRAG * (1. - (-DROP_DRAG * flight).exp());
        let flown = flown.min(DROP_REACH - bulge);
        let neck = if pinch < 1. { 1. - pinch * pinch } else { 0. };
        let fade = ((t - DROP_PINCH) / (1. - DROP_PINCH)).clamp(0., 1.);
        let along = flown * self.angle.sin() / perimeter.max(1.);
        let round = |x: f64, k: f64| (x * k).round() / k;
        DropShape {
            position: round((self.base + along).rem_euclid(1.), 10_000.),
            distance: round(bulge + flown * self.angle.cos(), 100.),
            // Swells as it pinches off, then shrinks a little as it flies.
            size: round(self.size * (0.6 + 0.4 * pinch) * (1. - 0.3 * fade), 100.),
            alpha: round((1. - fade).powf(1.2), 100.),
            base: round(self.base, 10_000.),
            neck: round(neck, 100.),
        }
    }
}

/// The meter of one window.
pub struct BorderMeter {
    level: f64,
    peak: f64,
    hold: u32,
    peak_speed: f64,
    /// Fast band envelopes, which shape the glow.
    fast: [f64; ALL],
    /// Slow band envelopes, which onsets stand out from.
    slow: [f64; ALL],
    /// Contrast of the glow between the bands.
    contrast: Contrast,
    last_fling: [f64; ALL],
    drops: [Option<InkDrop>; MAX_DROPS],
    /// Next slot to reuse when all are taken: the oldest.
    next_drop: usize,
    sent: BorderFrame,
}

impl BorderMeter {
    pub fn new(b: &Ballistics) -> Self {
        Self {
            level: 0.,
            peak: 0.,
            hold: 0,
            peak_speed: 0.,
            fast: [0.; ALL],
            slow: [0.; ALL],
            contrast: Contrast::new(b.dt),
            last_fling: [f64::NEG_INFINITY; ALL],
            drops: [None; MAX_DROPS],
            next_drop: 0,
            sent: BorderFrame::SILENT,
        }
    }
}

impl BorderMeter {
    /// Advances by one tick towards a target level and band levels (zeros once the window stops
    /// playing), flinging drops on onsets.
    pub fn step(
        &mut self,
        b: &Ballistics,
        target: f64,
        bands: &[f64; ALL],
        time: f64,
        rng: &mut Rng,
    ) {
        let coefficient = if target > self.level {
            b.attack
        } else {
            b.release
        };
        self.level += (target - self.level) * coefficient;

        if self.level >= self.peak {
            self.peak = self.level;
            self.hold = b.hold_ticks;
            self.peak_speed = 0.;
        } else if self.hold > 0 {
            self.hold -= 1;
        } else {
            self.peak_speed += PEAK_GRAVITY * b.dt;
            self.peak = (self.peak - self.peak_speed * b.dt).max(self.level);
        }

        // Bands: instant attack, quick release; onsets fling drops off their stretch.
        for band in 0..ALL {
            let fast = &mut self.fast[band];
            if bands[band] >= *fast {
                *fast = bands[band];
            } else {
                *fast += (bands[band] - *fast) * b.band_release;
            }
            let fast = *fast;
            let onset = fast - self.slow[band];
            self.slow[band] += (fast - self.slow[band]) * b.band_slow;

            if onset > ONSET && time - self.last_fling[band] > FLING_GAP {
                self.last_fling[band] = time;
                let strength = (0.5 * ((onset - ONSET) / 0.35).min(1.) + 0.5 * fast).min(1.);
                // A few drops of varied size, launched at varied angles off the normal.
                let count = 2 + (strength * 5.) as usize;
                for _ in 0..count {
                    self.add_drop(InkDrop {
                        base: (band_position(band) + (rng.next() - 0.5) * 0.012).rem_euclid(1.),
                        angle: (rng.next() - 0.5) * 1.5,
                        speed: (140. + 200. * rng.next()) * (0.6 + 0.6 * strength),
                        size: 2.2 + 3. * rng.next() * (0.6 + 0.4 * strength),
                        born: time,
                        life: 0.2 + 0.12 * rng.next(),
                    });
                }
            }
        }

        self.contrast.update(&self.fast);

        for slot in &mut self.drops {
            if slot.is_some_and(|d| time - d.born >= d.life) {
                *slot = None;
            }
        }
    }

    fn add_drop(&mut self, drop: InkDrop) {
        let slot = self
            .drops
            .iter()
            .position(Option::is_none)
            .unwrap_or_else(|| {
                let oldest = self.next_drop;
                self.next_drop = (self.next_drop + 1) % MAX_DROPS;
                oldest
            });
        self.drops[slot] = Some(drop);
    }

    /// What the border shows now, on a window with the given outline length.
    pub fn frame(&self, b: &Ballistics, time: f64, perimeter: f64) -> BorderFrame {
        let mut frame = BorderFrame::SILENT;
        for drop in self.drops.iter().flatten() {
            frame.drops[frame.drop_count] = drop.shape(time, perimeter);
            frame.drop_count += 1;
        }

        // Every stretch shows its band; the bands leading now swell to the full width.
        let shown: [f64; ALL] =
            std::array::from_fn(|band| self.contrast.apply_with_body(band, self.fast[band], 0.6));
        let profile = glow_profile(&shown);
        let widest = profile.iter().copied().fold(0., f64::max);
        let show_peak = b.hold_ticks > 0;
        let silent = self.level < SILENCE
            && (!show_peak || self.peak < SILENCE)
            && widest < SILENCE
            && frame.drop_count == 0;
        if silent {
            return frame;
        }

        let round = |x: f64| (x * 1000.).round() / 1000.;
        // The level gates the meter in niri, so it stays on while anything shows.
        let gate = if frame.drop_count == 0 { 0. } else { 0.01 };
        frame.level = round(self.level.max(widest).max(gate));
        frame.peak = if show_peak { round(self.peak) } else { 0. };
        frame.profile = profile.map(round);
        frame
    }

    /// Whether a frame differs enough from the last one sent to be worth sending.
    pub fn worth_sending(&self, frame: &BorderFrame) -> bool {
        let sent = &self.sent;
        frame.drop_count > 0
            || (frame.level - sent.level).abs() >= STEP
            || (frame.peak - sent.peak).abs() >= STEP
            || frame
                .profile
                .iter()
                .zip(&sent.profile)
                .any(|(a, b)| (a - b).abs() >= STEP)
            || (frame.is_silent() && !sent.is_silent())
    }

    pub fn mark_sent(&mut self, frame: &BorderFrame) {
        self.sent = frame.clone();
    }

    /// Whether the meter shows nothing and niri knows it: it can be dropped.
    pub fn is_done(&self, frame: &BorderFrame) -> bool {
        frame.is_silent() && self.sent.is_silent()
    }
}

/// Position of a band's stretch along the window outline: the spectrum wraps around the window
/// with the bass at the bottom and the highs at the top, the left channel on the left side and
/// the right channel on the right side.
pub fn band_position(band: usize) -> f64 {
    let along = (band % BANDS) as f64 + 0.5;
    let half = 0.5 * along / BANDS as f64;
    if band < BANDS {
        half
    } else {
        1. - half
    }
}

/// The glow width for equal stretches of the outline, from the bottom center clockwise: one
/// stretch per band, laid out like `band_position()`.
pub fn glow_profile(bands: &[f64; ALL]) -> [f64; PROFILE_LEN] {
    std::array::from_fn(|k| {
        if k < BANDS {
            // Left channel, bass to highs.
            bands[k]
        } else {
            // Right channel, highs back down to bass.
            bands[BANDS + (PROFILE_LEN - 1 - k)]
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ballistics() -> Ballistics {
        Ballistics::new(1. / 60., 10., 300., 1000.)
    }

    #[test]
    fn spectrum_wraps_bass_at_the_bottom_and_highs_at_the_top() {
        assert!(band_position(0) < 0.03);
        assert!((band_position(BANDS - 1) - 0.5).abs() < 0.03);
        assert!(band_position(0) < band_position(BANDS / 2));
        assert!(band_position(BANDS / 2) < band_position(BANDS - 1));
        assert!(band_position(BANDS) > 0.97);
        assert!((band_position(2 * BANDS - 1) - 0.5).abs() < 0.03);
    }

    #[test]
    fn glow_profile_swells_only_where_its_band_is() {
        let mut fast = [0.; ALL];
        fast[0] = 1.;
        let profile = glow_profile(&fast);
        assert_eq!(profile[0], 1.);
        assert!(profile[1..].iter().all(|v| *v == 0.));

        let mut fast = [0.; ALL];
        fast[ALL - 1] = 1.;
        assert_eq!(glow_profile(&fast)[PROFILE_LEN / 2], 1.);
    }

    #[test]
    fn drops_pinch_off_then_fly_and_fade() {
        let drop = InkDrop {
            base: 0.1,
            angle: 0.5,
            speed: 300.,
            size: 3.,
            born: 0.,
            life: 0.3,
        };
        let start = drop.shape(0., 2000.);
        assert_eq!((start.neck, start.alpha, start.position), (1., 1., 0.1));
        // It starts as a bulge on the glow.
        assert!(start.distance < drop.size);

        // Until it snaps it stays within about twice its size of the glow: a short neck.
        let pinching = drop.shape(0.3 * DROP_PINCH * 0.9, 2000.);
        assert!(pinching.neck > 0.);
        assert!(pinching.distance <= 2. * drop.size, "{pinching:?}");
        assert_eq!(pinching.position, 0.1);

        // Then it flies off, also along the outline at its angle.
        let snapped = drop.shape(0.3 * DROP_PINCH + 0.05, 2000.);
        assert_eq!(snapped.neck, 0.);
        assert!(snapped.distance > pinching.distance);
        assert!(snapped.position > 0.1);

        let late = drop.shape(0.29, 2000.);
        assert!(late.alpha < 0.1);
        assert!(late.distance <= DROP_REACH);
    }

    #[test]
    fn a_hit_flings_drops_and_silence_settles_to_nothing() {
        let b = ballistics();
        let mut rng = Rng::new(1);
        let mut meter = BorderMeter::new(&b);
        let mut time = 0.;

        // A sudden loud bass.
        let mut bands = [0.; ALL];
        bands[0] = 0.9;
        meter.step(&b, 0.9, &bands, time, &mut rng);
        let frame = meter.frame(&b, time, 2000.);
        assert!(frame.drop_count > 0);
        assert!(frame.profile[0] > 0.5);
        assert!(meter.worth_sending(&frame));
        meter.mark_sent(&frame);

        // Then silence: everything decays and the meter ends up done.
        let quiet = [0.; ALL];
        for _ in 0..600 {
            time += b.dt;
            meter.step(&b, 0., &quiet, time, &mut rng);
            let frame = meter.frame(&b, time, 2000.);
            if meter.worth_sending(&frame) {
                meter.mark_sent(&frame);
            }
        }
        let frame = meter.frame(&b, time, 2000.);
        assert!(frame.is_silent());
        assert!(meter.is_done(&frame));
        assert!(!meter.worth_sending(&frame));
    }

    #[test]
    fn drops_never_exceed_the_pool() {
        let b = ballistics();
        let mut rng = Rng::new(7);
        let mut meter = BorderMeter::new(&b);
        let mut time = 0.;
        // Every band hits on every gap.
        for i in 0..200 {
            time += b.dt;
            let bands = if i % 8 == 0 { [1.; ALL] } else { [0.; ALL] };
            meter.step(&b, 1., &bands, time, &mut rng);
            assert!(meter.frame(&b, time, 2000.).drop_count <= MAX_DROPS);
        }
    }
}
