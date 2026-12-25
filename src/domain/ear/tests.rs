use std::f32::consts::TAU;

use super::*;

const RATE: f32 = 48_000.;

fn play(secs: f32, sound: impl Fn(f32) -> f32) -> Vec<Heard> {
    let mut heard = Vec::new();
    let samples: Vec<_> = (0..(secs * RATE) as usize)
        .flat_map(|i| [sound(i as f32 / RATE); 2])
        .collect();
    let mut ear = Ear::new();
    // In pieces as they come from the audio thread.
    for piece in samples.chunks(2 * 1000) {
        ear.push(piece, |step| heard.push(*step));
    }
    heard
}

/// A tone with overtones, as an instrument has.
fn tone(hz: f32, t: f32) -> f32 {
    (1..=4)
        .map(|n| (TAU * hz * n as f32 * t).sin() / (n * n) as f32)
        .sum::<f32>()
        * 0.2
}

fn step_at(secs: f32) -> usize {
    (secs / STEP) as usize
}

#[test]
fn a_note_holds_on_for_as_long_as_it_sounds() {
    let heard = play(2., |t| {
        if (0.5..1.5).contains(&t) {
            tone(220., t)
        } else {
            0.
        }
    });
    let on: Vec<_> = heard
        .iter()
        .map(|h| h.notes.iter().flatten().count())
        .collect();
    assert!(on[..step_at(0.5)].iter().all(|n| *n == 0));
    assert!(
        on[step_at(0.7)..step_at(1.45)].iter().all(|n| *n == 1),
        "{on:?}"
    );
    assert!(on[step_at(1.65)..].iter().all(|n| *n == 0), "{on:?}");
    // It fades right when it ends.
    let late = heard[step_at(1.58)].notes.iter().flatten().next();
    assert!(late.is_none_or(|n| n.strength < 0.5), "{late:?}");
    let ids: Vec<_> = heard
        .iter()
        .flat_map(|h| h.notes)
        .flatten()
        .map(|n| n.id)
        .collect();
    assert!(ids.windows(2).all(|pair| pair[0] == pair[1]));
    let note = heard[step_at(1.2)].notes.iter().flatten().next().copied();
    assert!(note.is_some_and(|n| (n.pitch - 57.).abs() < 0.2 && n.strength > 0.8));
}

#[test]
fn a_bass_and_a_tune_are_two_notes_of_two_parts() {
    let heard = play(1.5, |t| tone(82.4, t) + tone(440., t) * 0.7);
    let mut notes: Vec<_> = heard[step_at(1.)].notes.iter().flatten().collect();
    notes.sort_by(|a, b| a.pitch.total_cmp(&b.pitch));
    let pitches: Vec<_> = notes.iter().map(|n| n.pitch.round()).collect();
    assert_eq!(pitches, [40., 69.]);
    assert!(notes[0].part < notes[1].part);
}

#[test]
fn a_voice_that_trembles_stays_one_note() {
    let heard = play(2., |t| {
        // Half a semitone each way, 5.5 times a second.
        let hz = 330.;
        let phase = hz * t - hz * 0.0293 / (TAU * 5.5) * (TAU * 5.5 * t).cos();
        (TAU * phase).sin() * 0.2
    });
    let later = &heard[step_at(0.6)..];
    let id = later[0].notes.iter().flatten().next().map(|n| n.id);
    for step in later {
        assert_eq!(step.notes.iter().flatten().next().map(|n| n.id), id);
    }
    let note = later
        .last()
        .and_then(|h| h.notes.iter().flatten().next().copied());
    assert!(note.is_some_and(|n| n.tremble > 0.12), "{note:?}");
}

#[test]
fn a_note_that_is_covered_for_a_moment_goes_on_and_one_struck_again_is_another() {
    let ids = |sound: fn(f32) -> f32| {
        let heard = play(2., sound);
        let mut ids: Vec<_> = heard
            .iter()
            .flat_map(|h| h.notes)
            .flatten()
            .map(|n| n.id)
            .collect();
        ids.dedup();
        ids.len()
    };
    // Something without a pitch, as loud as it.
    let noise = |t: f32| ((t * 48_000.).round() * 12.9898).sin() * 43_758.547 % 1. * 0.5;
    let heard = play(2., |t| {
        tone(110., t)
            + if (1.0..1.12).contains(&t) {
                noise(t)
            } else {
                0.
            }
    });
    let bass = |h: &Heard| {
        h.notes
            .iter()
            .flatten()
            .find(|n| (n.pitch - 45.).abs() < 0.8)
            .map(|n| n.id)
    };
    let first = bass(&heard[step_at(0.8)]);
    assert!(first.is_some());
    assert_eq!(bass(&heard[step_at(1.8)]), first);
    assert_eq!(ids(|t| tone(110., t) * (-(t % 1.) * 4.).exp()), 2);
}

#[test]
fn hits_are_heard_once_and_hold_no_note() {
    // A drum twice a second.
    let heard = play(4., |t| {
        let since = t % 0.5;
        (TAU * 60. * since).sin() * (-since * 30.).exp() * 0.6
    });
    let hits = heard.iter().filter(|h| h.hits[0] > 0.).count();
    assert!((7..=8).contains(&hits), "{hits}");
    let held = heard
        .iter()
        .filter(|h| h.notes.iter().flatten().any(|n| n.held > 0.2));
    assert_eq!(held.count(), 0);
}

#[test]
fn silence_is_silent() {
    assert!(play(1., |_| 0.).iter().all(|h| *h == Heard::default()));
}
