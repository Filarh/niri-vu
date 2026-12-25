//! Listens to raw stereo f32 at 48 kHz from stdin as fast as it can: cost, and what it heard.
#[allow(dead_code)]
#[path = "../src/domain/ear/mod.rs"]
mod ear;

use std::io::Read;
use std::time::Instant;

fn main() {
    let mut bytes = Vec::new();
    std::io::stdin().read_to_end(&mut bytes).unwrap();
    let samples: Vec<f32> = bytes
        .chunks_exact(4)
        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect();
    let secs = samples.len() as f32 / 96_000.;
    let mut heard = Vec::with_capacity((secs / ear::STEP) as usize + 1);
    let mut ear = ear::Ear::new();
    let start = Instant::now();
    for piece in samples.chunks(2048) {
        ear.push(piece, |step| heard.push(*step));
    }
    let took = start.elapsed().as_secs_f32();
    if std::env::args().any(|arg| arg == "--pasos") {
        for (i, h) in heard.iter().enumerate() {
            let notes: Vec<_> = h
                .notes
                .iter()
                .flatten()
                .map(|n| {
                    format!(
                        "{}:{:.1}:{:.2}:{:.2}:{}",
                        n.id, n.pitch, n.strength, n.tremble, n.part
                    )
                })
                .collect();
            println!(
                "{:.3} {:.2},{:.2},{:.2} {}",
                i as f32 * ear::STEP,
                h.hits[0],
                h.hits[1],
                h.hits[2],
                notes.join(" ")
            );
        }
        return;
    }
    let mut held = std::collections::HashMap::new();
    for note in heard.iter().flat_map(|h| h.notes).flatten() {
        held.insert(note.id, note.held);
    }
    let long = held.values().filter(|held| **held > 0.4).count();
    let hits: [usize; 3] = std::array::from_fn(|i| heard.iter().filter(|h| h.hits[i] > 0.).count());
    let sounding = heard
        .iter()
        .map(|h| h.notes.iter().flatten().count())
        .sum::<usize>() as f32
        / heard.len() as f32;
    println!("{secs:.0} s en {:.0} ms = {:.3} % de un núcleo | notas {} (largas {long}), {sounding:.1} a la vez | golpes/s {:.1} {:.1} {:.1}",
        took * 1e3, took / secs * 100., held.len(), hits[0] as f32 / secs, hits[1] as f32 / secs, hits[2] as f32 / secs);
}
