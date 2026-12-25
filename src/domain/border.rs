//! What the ink behind a window needs to know of its sound: the notes that hold on, and every hit
//! once. Pure and deterministic.

use super::ear::{Heard, Note, HITS, NOTES};

/// Smallest changes of a note worth sending: strength, and pitch in semitones.
const STRONGER: f32 = 0.02;
const HIGHER: f32 = 0.04;
/// How many frames a note that doesn't change goes unsent at most: niri takes a sound that it hears
/// nothing of for longer to be over.
const UNSENT: u32 = 4;

/// What a window sounds like.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BorderFrame {
    pub notes: [Option<Note>; NOTES],
    /// The hardest hits since the last frame that was sent: low, middle and high.
    pub hits: [f32; HITS],
}

impl BorderFrame {
    pub fn notes(&self) -> impl Iterator<Item = &Note> {
        self.notes.iter().flatten()
    }

    /// The strongest of all of it.
    pub fn level(&self) -> f32 {
        self.notes()
            .map(|note| note.strength)
            .chain(self.hits)
            .fold(0., f32::max)
    }

    pub fn is_silent(&self) -> bool {
        self.notes().next().is_none() && self.hits == [0.; HITS]
    }
}

/// The sound of one window.
#[derive(Default)]
pub struct BorderMeter {
    frame: BorderFrame,
    sent: BorderFrame,
    /// How many frames ago that was.
    since: u32,
}

impl BorderMeter {
    /// Takes what is heard now, nothing once the window stopped playing.
    pub fn step(&mut self, heard: &Heard) {
        self.since += 1;
        self.frame.notes = heard.notes;
        for (hit, heard) in self.frame.hits.iter_mut().zip(heard.hits) {
            *hit = hit.max(heard);
        }
    }

    pub fn frame(&self) -> &BorderFrame {
        &self.frame
    }

    /// Whether it differs enough from the last one sent to be worth sending.
    pub fn is_worth_sending(&self) -> bool {
        let differs = |a: &Option<Note>, b: &Option<Note>| match (a, b) {
            (Some(a), Some(b)) => {
                a.id != b.id
                    || (a.strength - b.strength).abs() >= STRONGER
                    || (a.pitch - b.pitch).abs() >= HIGHER
            }
            (a, b) => a.is_some() != b.is_some(),
        };
        let mut notes = self.frame.notes.iter().zip(&self.sent.notes);
        let is_due = self.since >= UNSENT && self.frame.notes().next().is_some();
        is_due || self.frame.hits != [0.; HITS] || notes.any(|(a, b)| differs(a, b))
    }

    pub fn mark_sent(&mut self) {
        self.sent = self.frame.clone();
        self.since = 0;
        // Every hit is sent once.
        self.frame.hits = [0.; HITS];
    }

    /// Whether nothing sounds and niri knows it.
    pub fn is_done(&self) -> bool {
        self.frame.is_silent() && self.sent.notes().next().is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn heard(strength: f32, pitch: f32, low: f32) -> Heard {
        let mut heard = Heard::default();
        heard.notes[2] = Some(Note {
            id: 9,
            pitch,
            strength,
            ..Note::default()
        });
        heard.hits[0] = low;
        heard
    }

    #[test]
    fn every_hit_is_sent_once_even_if_the_sink_was_busy() {
        let mut meter = BorderMeter::default();
        meter.step(&heard(0.5, 60., 0.8));
        meter.step(&heard(0.5, 60., 0.));
        assert!(meter.is_worth_sending());
        assert_eq!(meter.frame().hits[0], 0.8);
        assert_eq!(meter.frame().level(), 0.8);
        meter.mark_sent();
        meter.step(&heard(0.5, 60., 0.));
        assert!(!meter.is_worth_sending());
    }

    #[test]
    fn a_note_that_does_not_change_is_still_sent_now_and_then() {
        let mut meter = BorderMeter::default();
        let mut sent = 0;
        for _ in 0..30 {
            meter.step(&heard(0.5, 60., 0.));
            if meter.is_worth_sending() {
                meter.mark_sent();
                sent += 1;
            }
        }
        assert_eq!(sent, 8);
    }

    #[test]
    fn what_a_note_does_is_sent_and_its_end_too() {
        let mut meter = BorderMeter::default();
        meter.step(&heard(0.5, 60., 0.));
        meter.mark_sent();
        meter.step(&heard(0.5, 60.2, 0.));
        assert!(meter.is_worth_sending());
        meter.step(&Heard::default());
        assert!(meter.is_worth_sending() && !meter.is_done());
        meter.mark_sent();
        assert!(meter.is_done());
    }
}
