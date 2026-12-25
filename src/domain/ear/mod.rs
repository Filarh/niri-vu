//! Hears what plays rather than how loud it is: notes that hold on and hits, as they happen. It
//! only knows what has already sounded, and learns the song from that while it plays.
//!
//! Everything is allocated up front and every step costs the same, so it can run on the audio
//! thread.

mod hits;
mod low_rate;
mod notes;
mod parts;
mod spectrum;

pub use hits::{Hit, HITS};
pub use notes::{Note, NOTES};

use hits::Hits;
use low_rate::LowRate;
use notes::Notes;
use parts::Parts;
use spectrum::Spectrum;

/// Seconds between two steps.
pub const STEP: f32 = spectrum::HOP as f32 / low_rate::RATE;

/// What sounds right now.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Heard {
    /// Notes that hold on. A note keeps its place for as long as it sounds.
    pub notes: [Option<Note>; NOTES],
    /// Hits since the last step: low, middle and high.
    pub hits: [Hit; HITS],
}

pub struct Ear {
    low_rate: LowRate,
    spectrum: Spectrum,
    notes: Notes,
    parts: Parts,
    hits: Hits,
}

impl Ear {
    pub fn new() -> Self {
        Self {
            low_rate: LowRate::default(),
            spectrum: Spectrum::new(),
            notes: Notes::default(),
            parts: Parts::default(),
            hits: Hits::default(),
        }
    }

    /// Takes interleaved stereo samples and calls `on_step` for every step that they complete.
    pub fn push(&mut self, samples: &[f32], mut on_step: impl FnMut(&Heard)) {
        for frame in samples.chunks_exact(2) {
            let Some(sample) = self.low_rate.push((frame[0] + frame[1]) * 0.5) else {
                continue;
            };
            if let Some(power) = self.spectrum.push(sample) {
                let hits = self.hits.step(power);
                let mut notes = self.notes.step(power);
                self.parts.step(&mut notes);
                on_step(&Heard { notes, hits });
            }
        }
    }
}

#[cfg(test)]
mod tests;
