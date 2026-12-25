//! Hits: sudden rises that stand out of what the song usually does. What counts as one is learned
//! from the song itself, so a steady beat sets its own bar.

use super::spectrum::{Power, BIN, BINS};
use super::STEP;

/// Low, middle and high.
pub const HITS: usize = 3;

/// How hard each hit is, from 0 for none to 1.
pub type Hit = f32;

/// Upper edges in Hz of all but the highest.
const EDGES: [f32; HITS - 1] = [150., 2000.];
/// Least rise in dB.
const RISE: f32 = 5.;
/// How far over the usual rise it has to be, in usual deviations.
const STAND_OUT: f32 = 2.;
/// Rise over the least that makes the hardest hit, in dB.
const HARDEST: f32 = 18.;
/// How long the song is remembered for, in seconds.
const MEMORY: f32 = 6.;
/// Shortest time between two hits, in seconds.
const GAP: f32 = 0.11;
/// How far below the loudest of late a hit may be, in dB.
const RANGE: f32 = 24.;

#[derive(Clone, Copy)]
struct Register {
    /// Level of the last two steps in dB.
    levels: [f32; 2],
    /// Usual rise of what rises, and its deviation.
    usual: f32,
    deviation: f32,
    loudest: f32,
    since: f32,
}

pub struct Hits([Register; HITS]);

impl Default for Hits {
    fn default() -> Self {
        Self(
            [Register {
                levels: [-90.; 2],
                usual: 0.,
                deviation: 0.,
                loudest: -60.,
                since: GAP,
            }; HITS],
        )
    }
}

impl Hits {
    pub fn step(&mut self, power: &Power) -> [Hit; HITS] {
        let edge = |i: usize| (EDGES[i] / BIN) as usize;
        let ranges = [1..edge(0), edge(0)..edge(1), edge(1)..BINS];
        let mut hits = [0.; HITS];
        for ((hit, register), range) in hits.iter_mut().zip(&mut self.0).zip(ranges) {
            *hit = register.step(power[range].iter().sum());
        }
        hits
    }
}

impl Register {
    fn step(&mut self, power: f32) -> Hit {
        let level = 10. * (power + 1e-9).log10();
        // Over two steps, since a hit can fall between them.
        let rise = level - self.levels[1].min(self.levels[0]);
        self.levels = [level, self.levels[0]];
        self.since += STEP;
        self.loudest = level.max(self.loudest - STEP * 2.).max(-60.);

        let bar = RISE.max(self.usual + STAND_OUT * self.deviation);
        if rise > 1. {
            let learn = STEP / MEMORY * 4.;
            self.deviation += ((rise - self.usual).abs() - self.deviation) * learn;
            self.usual += (rise - self.usual) * learn;
        }
        if rise < bar || self.since < GAP || level < self.loudest - RANGE {
            return 0.;
        }
        self.since = 0.;
        let hard = ((rise - RISE) / HARDEST).clamp(0., 1.);
        let loud = 1. - (self.loudest - level) / RANGE;
        (0.35 + 0.65 * hard) * loud.clamp(0.2, 1.)
    }
}
