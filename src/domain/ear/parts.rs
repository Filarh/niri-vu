//! The parts of a song, such as its bass line and its tune: where its notes gather. They're learned
//! from the notes as they come and slowly forgotten, so the next song needs no notice.

use super::notes::{Note, NOTES};
use super::STEP;

/// Parts from low to high.
const PARTS: usize = 4;
/// Where they're looked for at first, in semitones: bass, accompaniment, tune and what is above.
const FIRST: [f32; PARTS] = [38., 52., 64., 77.];
/// How fast a part moves to its notes, per second.
const LEARN: f32 = 0.25;
/// How fast it goes back when it has none, per second.
const FORGET: f32 = 0.02;
/// Least distance between two parts, in semitones.
const APART: f32 = 5.;

pub struct Parts {
    centers: [f32; PARTS],
    /// Part of the latest note of every place, along with its id.
    known: [(u32, u8); NOTES],
}

impl Default for Parts {
    fn default() -> Self {
        Self {
            centers: FIRST,
            known: [(0, 0); NOTES],
        }
    }
}

impl Parts {
    /// Tells every note its part. A note stays in the one where it began.
    pub fn step(&mut self, notes: &mut [Option<Note>; NOTES]) {
        for (center, first) in self.centers.iter_mut().zip(FIRST) {
            *center += (first - *center) * FORGET * STEP;
        }
        for (note, known) in notes.iter_mut().zip(&mut self.known) {
            let Some(note) = note else { continue };
            if known.0 != note.id {
                let distance = |i: &usize| (self.centers[*i] - note.pitch).abs();
                let nearest = (0..PARTS).min_by(|a, b| distance(a).total_cmp(&distance(b)));
                *known = (note.id, nearest.unwrap_or(0) as u8);
            }
            note.part = known.1;
            let i = usize::from(note.part);
            let below = i
                .checked_sub(1)
                .map_or(f32::MIN, |i| self.centers[i] + APART);
            let above = self.centers.get(i + 1).map_or(f32::MAX, |c| c - APART);
            let to =
                self.centers[i] + (note.pitch - self.centers[i]) * LEARN * note.strength * STEP;
            self.centers[i] = to.max(below).min(above);
        }
    }
}
