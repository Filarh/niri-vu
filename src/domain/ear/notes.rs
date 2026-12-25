//! Notes that hold on: peaks of the spectrum along with their overtones, followed for as long as
//! they sound.

use super::spectrum::{Power, BIN, BINS};
use super::STEP;

/// Most notes at once.
pub const NOTES: usize = 6;

/// Lowest and highest note in Hz.
const LOWEST: f32 = 45.;
const HIGHEST: f32 = 1500.;
/// How much a peak stands out of what is around it, as power.
const STAND_OUT: f32 = 6.;
/// Most peaks that are looked at.
const PEAKS: usize = 28;
const OVERTONES: usize = 5;
/// How far off an overtone may be, relative to its frequency.
const DETUNED: f32 = 0.025;
/// Semitones that a note can glide between two steps: a voice slides and trembles.
const GLIDE: f32 = 0.8;
/// How long it takes to be sure of a note, in seconds.
const SURE: f32 = 0.085;
/// How long other sounds may cover a note, in seconds: at first, how much of the time that it has
/// held on already, and at most.
const COVERED: f32 = 0.065;
const COVERED_HELD: f32 = 0.35;
const COVERED_MOST: f32 = 0.24;
/// What has to be left at its pitch for it to be covered rather than over, as amplitude.
const LEFT: f32 = 0.45;
/// How far below the loudest of late a note may begin, and how far it may fade, as amplitude.
const FAINT: f32 = 0.07;
const FADED: f32 = 0.025;
/// How much stronger a note gets at once if it's struck again: that's another note.
const STRUCK: f32 = 0.3;
/// How long the loudest is remembered for, in seconds.
const MEMORY: f32 = 5.;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Note {
    /// Different for every note.
    pub id: u32,
    /// In semitones, 69 for the A at 440 Hz.
    pub pitch: f32,
    /// Relative to the loudest of late, from 0 to 1.
    pub strength: f32,
    /// How long it has held on, in seconds.
    pub held: f32,
    /// How much its pitch trembles, in semitones: voices do, keys don't.
    pub tremble: f32,
    /// Part of the song that it belongs to, as learned so far.
    pub part: u8,
}

#[derive(Clone, Copy, Default)]
struct Peak {
    hz: f32,
    amplitude: f32,
}

#[derive(Clone, Copy)]
struct Followed {
    note: Note,
    /// Slow pitch that it trembles around.
    center: f32,
    unheard: f32,
    /// Strength of the last two steps.
    before: [f32; 2],
    /// Amplitude at its pitch, without overtones, when it was last heard.
    alone: f32,
}

#[derive(Default)]
pub struct Notes {
    followed: [Option<Followed>; NOTES],
    loudest: f32,
    next: u32,
}

pub fn pitch(hz: f32) -> f32 {
    69. + 12. * (hz / 440.).log2()
}

/// What sounds at a pitch, whether it stands out or not.
fn amplitude_at(power: &Power, pitch: f32) -> f32 {
    let hz = 440. * ((pitch - 69.) / 12.).exp2();
    let k = ((hz / BIN).round() as usize).clamp(1, BINS - 2);
    power[k - 1..=k + 1]
        .iter()
        .fold(0f32, |a, b| a.max(*b))
        .sqrt()
}

impl Notes {
    pub fn step(&mut self, power: &Power) -> [Option<Note>; NOTES] {
        let mut peaks = peaks(power);
        let strongest = peaks.iter().map(|peak| peak.amplitude).fold(0., f32::max);
        self.loudest = strongest
            .max(self.loudest * (1. - STEP / MEMORY))
            .max(0.002);

        let mut taken = [false; NOTES];
        for _ in 0..NOTES {
            let Some((hz, amplitude, alone)) = take_strongest(&mut peaks) else {
                break;
            };
            let strength = (amplitude / self.loudest).min(1.);
            if strength < FADED {
                break;
            }
            self.hear(pitch(hz), strength.sqrt(), alone, &mut taken);
        }

        for (followed, taken) in self.followed.iter_mut().zip(taken) {
            if let Some(it) = followed.as_mut().filter(|_| !taken) {
                it.unheard += STEP;
                // One that isn't sure yet has to be there every time.
                let left = amplitude_at(power, it.note.pitch) / it.alone;
                let patience = if left < LEFT {
                    // It's over, and sounds like it.
                    it.note.strength *= left.sqrt();
                    COVERED
                } else {
                    (COVERED + it.note.held * COVERED_HELD).min(COVERED_MOST)
                };
                if it.note.held < SURE || it.unheard > patience {
                    *followed = None;
                }
            }
        }
        self.followed.map(|followed| {
            let note = followed?.note;
            (note.held >= SURE).then_some(note)
        })
    }

    fn hear(&mut self, pitch: f32, strength: f32, alone: f32, taken: &mut [bool; NOTES]) {
        let distance = |it: &Followed| (it.note.pitch - pitch).abs();
        let near = (0..NOTES)
            .filter(|i| !taken[*i])
            .filter_map(|i| Some((i, distance(self.followed[i].as_ref()?))))
            .filter(|(_, distance)| *distance < GLIDE)
            .min_by(|a, b| a.1.total_cmp(&b.1));
        if let Some((i, _)) = near {
            taken[i] = true;
            if let Some(it) = &mut self.followed[i] {
                it.unheard = 0.;
                it.alone = alone;
                let struck = strength - it.before[0].min(it.before[1]) > STRUCK;
                it.before = [strength, it.before[0]];
                if struck && it.note.held > 2. * SURE {
                    self.next = self.next.wrapping_add(1);
                    it.note.id = self.next;
                    it.note.held = SURE;
                }
                it.center += (pitch - it.center) * 0.15;
                let note = &mut it.note;
                note.tremble += ((pitch - it.center).abs() - note.tremble) * 0.15;
                note.pitch = pitch;
                note.strength += (strength - note.strength) * 0.5;
                note.held += STEP;
            }
            return;
        }
        if strength < FAINT.sqrt() {
            return;
        }
        if let Some(i) = (0..NOTES).find(|i| self.followed[*i].is_none()) {
            taken[i] = true;
            self.next = self.next.wrapping_add(1);
            self.followed[i] = Some(Followed {
                note: Note {
                    id: self.next,
                    pitch,
                    strength,
                    held: 0.,
                    tremble: 0.,
                    part: 0,
                },
                center: pitch,
                unheard: 0.,
                before: [strength; 2],
                alone,
            });
        }
    }
}

/// The peaks that stand out, from low to high. The rest have no amplitude.
fn peaks(power: &Power) -> [Peak; PEAKS] {
    const AROUND: usize = 5;
    let mut peaks = [Peak::default(); PEAKS];
    let mut found = 0;
    let last = ((HIGHEST * 3. / BIN) as usize).min(BINS - AROUND - 1);
    for k in 3..last {
        let (a, b, c) = (power[k - 1], power[k], power[k + 1]);
        if b < 1e-8 || a >= b || c > b {
            continue;
        }
        let around = k.saturating_sub(AROUND)..k + AROUND + 1;
        // Apart from the peak itself, which is 3 bins wide.
        let rest = power[around.clone()].iter().sum::<f32>() - a - b - c;
        if b < STAND_OUT * rest / (around.len() - 3) as f32 {
            continue;
        }
        let [a, b, c] = [a, b, c].map(|x| (x + 1e-12).ln());
        let off = 0.5 * (a - c) / (a - 2. * b + c);
        let peak = Peak {
            hz: (k as f32 + off) * BIN,
            amplitude: (b * 0.5).exp(),
        };
        if found < PEAKS {
            peaks[found] = peak;
            found += 1;
        } else if let Some(least) = peaks
            .iter_mut()
            .min_by(|a, b| a.amplitude.total_cmp(&b.amplitude))
        {
            if least.amplitude < peak.amplitude {
                *least = peak;
            }
        }
    }
    peaks
}

/// Takes out the note that explains the most of the peaks, with its overtones.
///
/// Returns its frequency, its amplitude and that of its lowest peak alone.
fn take_strongest(peaks: &mut [Peak; PEAKS]) -> Option<(f32, f32, f32)> {
    let overtone = |peaks: &[Peak; PEAKS], hz: f32| {
        (0..PEAKS)
            .filter(|i| peaks[*i].amplitude > 0. && (peaks[*i].hz - hz).abs() < hz * DETUNED)
            .max_by(|a, b| peaks[*a].amplitude.total_cmp(&peaks[*b].amplitude))
    };
    let mut best = (0., 0., 0.);
    for peak in peaks.iter() {
        if peak.amplitude == 0. || !(LOWEST..HIGHEST).contains(&peak.hz) {
            continue;
        }
        let mut sum = peak.amplitude;
        for n in 2..=OVERTONES {
            if let Some(i) = overtone(peaks, peak.hz * n as f32) {
                sum += peaks[i].amplitude / n as f32;
            }
        }
        if sum > best.0 {
            best = (sum, peak.hz, peak.amplitude);
        }
    }
    let (sum, hz, amplitude) = best;
    if sum == 0. {
        return None;
    }
    for n in 1..=OVERTONES {
        if let Some(i) = overtone(peaks, hz * n as f32) {
            // Another note can share an overtone: then it's louder than it would be otherwise.
            peaks[i].amplitude = (peaks[i].amplitude - amplitude / n as f32).max(0.);
        }
    }
    Some((hz, sum, amplitude))
}
