//! The application core: one tick reads the audio source once and feeds both sinks, the window
//! borders and the bar, from the same analysis.

use std::collections::HashMap;

use crate::domain::bar::BarMeter;
use crate::domain::border::{Ballistics, BorderMeter};
use crate::domain::rng::Rng;
use crate::domain::spectrum::{band_to_level, peak_to_level, ALL};
use crate::ports::{AudioSource, BarSink, BorderSink};

pub struct App<A, B, R> {
    pub source: A,
    pub border: B,
    pub bar: Option<R>,
    ballistics: Ballistics,
    floor_db: f64,
    meters: HashMap<u64, BorderMeter>,
    bar_meter: BarMeter,
    bar_wet: bool,
    rng: Rng,
    time: f64,
    /// Every playing window's target level and band levels, reused every tick.
    targets: HashMap<u64, (f64, [f64; ALL])>,
}

impl<A: AudioSource, B: BorderSink, R: BarSink> App<A, B, R> {
    pub fn new(
        source: A,
        border: B,
        bar: Option<R>,
        ballistics: Ballistics,
        floor_db: f64,
    ) -> Self {
        Self {
            source,
            border,
            bar,
            ballistics,
            floor_db,
            meters: HashMap::new(),
            bar_meter: BarMeter::new(ballistics.dt),
            bar_wet: false,
            rng: Rng::new(0x5eed),
            time: 0.,
            targets: HashMap::new(),
        }
    }

    /// Runs one tick. Returns whether anything still shows, so that ticking should go on.
    pub fn tick(&mut self) -> bool {
        let b = self.ballistics;
        self.time += b.dt;
        let time = self.time;

        // Read every stream once: the loudest per window, and per band for the bar.
        let Self {
            source,
            targets,
            meters,
            floor_db,
            ..
        } = self;
        targets.clear();
        let mut bar_bands = [0f64; ALL];
        source.read(b.dt, &mut |windows, peak, amplitudes| {
            let level = peak_to_level(peak, *floor_db);
            let bands: [f64; ALL] =
                std::array::from_fn(|i| band_to_level(amplitudes[i], i, *floor_db));
            for (bar, band) in bar_bands.iter_mut().zip(bands) {
                *bar = bar.max(band);
            }
            for window in windows {
                let target = targets.entry(*window).or_insert((0., [0.; ALL]));
                target.0 = target.0.max(level);
                for (t, band) in target.1.iter_mut().zip(bands) {
                    *t = t.max(band);
                }
                if level > 0. {
                    meters
                        .entry(*window)
                        .or_insert_with(|| BorderMeter::new(&b));
                }
            }
        });

        if let Some(bar) = &mut self.bar {
            self.bar_meter.step(&bar_bands, &mut self.rng);
            let frame = self.bar_meter.frame();
            bar.show(&frame);
            self.bar_wet = !frame.is_dry();
        }

        let ready = self.border.ready();
        let Self {
            border,
            meters,
            targets,
            rng,
            ..
        } = self;
        meters.retain(|window, meter| {
            let Some(perimeter) = border.perimeter(*window) else {
                // The window is gone.
                return false;
            };
            // Windows that stopped playing decay towards 0.
            let (target, bands) = targets.get(window).copied().unwrap_or((0., [0.; ALL]));
            meter.step(&b, target, &bands, time, rng);
            let frame = meter.frame(&b, time, perimeter);
            if ready && meter.worth_sending(&frame) {
                border.show(*window, &frame);
                meter.mark_sent(&frame);
            }
            !meter.is_done(&frame)
        });
        self.border.flush();

        let showing = !self.meters.is_empty() || self.bar_wet;
        if !showing {
            self.source.sleep();
        }
        showing
    }

    /// Whether the app should be ticking.
    pub fn is_active(&self) -> bool {
        !self.meters.is_empty() || self.bar_wet || self.source.is_awake()
    }

    /// Clears every border before exiting.
    pub fn clear(&mut self) {
        for (window, meter) in self.meters.drain() {
            let silent = crate::domain::border::BorderFrame::SILENT;
            if !meter.is_done(&silent) {
                self.border.show(window, &silent);
            }
        }
        self.border.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::bar::BarFrame;
    use crate::domain::border::BorderFrame;
    use crate::domain::spectrum::{Amplitudes, Analyzer};

    /// A source playing scripted readings, one per tick, on window 1.
    struct ScriptedSource {
        readings: Vec<(f32, Amplitudes)>,
        tick: usize,
        asleep: bool,
    }

    impl AudioSource for ScriptedSource {
        fn read(&mut self, _dt: f64, f: &mut dyn FnMut(&[u64], f32, &Amplitudes)) {
            if let Some((peak, bands)) = self.readings.get(self.tick) {
                f(&[1], *peak, bands);
            }
            self.tick += 1;
        }
        fn is_awake(&self) -> bool {
            !self.asleep
        }
        fn sleep(&mut self) {
            self.asleep = true;
        }
    }

    /// Recorded PCM through the real analysis, a tick's worth of samples at a time.
    struct PcmSource {
        samples: Vec<f32>,
        pos: usize,
        analyzer: Analyzer,
    }

    impl AudioSource for PcmSource {
        fn read(&mut self, dt: f64, f: &mut dyn FnMut(&[u64], f32, &Amplitudes)) {
            let len = (dt * 48_000.) as usize * 2;
            let end = (self.pos + len).min(self.samples.len());
            let chunk = &self.samples[self.pos..end];
            self.pos = end;
            let peak = chunk.iter().fold(0f32, |m, s| m.max(s.abs()));
            let mut bands = [0f32; ALL];
            self.analyzer.push(chunk, |b| {
                for (m, x) in bands.iter_mut().zip(b) {
                    *m = m.max(*x);
                }
            });
            f(&[1], peak, &bands);
        }
        fn is_awake(&self) -> bool {
            true
        }
        fn sleep(&mut self) {}
    }

    #[derive(Default)]
    struct RecordingBorder {
        frames: Vec<(u64, BorderFrame)>,
        busy: bool,
        closed: bool,
    }

    impl BorderSink for RecordingBorder {
        fn ready(&mut self) -> bool {
            !self.busy
        }
        fn perimeter(&self, _window: u64) -> Option<f64> {
            (!self.closed).then_some(2000.)
        }
        fn show(&mut self, window: u64, frame: &BorderFrame) {
            self.frames.push((window, frame.clone()));
        }
        fn flush(&mut self) {}
    }

    #[derive(Default)]
    struct RecordingBar {
        frames: Vec<BarFrame>,
    }

    impl BarSink for RecordingBar {
        fn show(&mut self, frame: &BarFrame) {
            self.frames.push(frame.clone());
        }
    }

    fn ballistics() -> Ballistics {
        Ballistics::new(1. / 60., 10., 300., 1000.)
    }

    fn fixture() -> Vec<f32> {
        include_bytes!("../tests/fixtures/funkorama-2s.s16le")
            .chunks_exact(2)
            .map(|b| f32::from(i16::from_le_bytes([b[0], b[1]])) / 32768.)
            .collect()
    }

    #[test]
    fn music_drives_both_sinks_and_silence_stops_everything() {
        let mut samples = fixture();
        // Then three seconds of silence: the release and the falling peak take about 2.5 s.
        samples.extend(std::iter::repeat_n(0., 3 * 96_000));
        let source = PcmSource {
            samples,
            pos: 0,
            analyzer: Analyzer::new(),
        };
        let mut app = App::new(
            source,
            RecordingBorder::default(),
            Some(RecordingBar::default()),
            ballistics(),
            -45.,
        );

        let mut showing = true;
        for _ in 0..300 {
            showing = app.tick();
        }
        assert!(!showing, "still showing after three seconds of silence");

        let border = &app.border.frames;
        let bar = &app.bar.as_ref().unwrap().frames;
        // The music shows on the border and the bar, with drops flung on its hits.
        assert!(border.len() > 30, "{}", border.len());
        assert!(border.iter().any(|(_, f)| f.drop_count > 0));
        assert!(bar.iter().any(|f| f.droplet_count > 0));
        // The glow varies strongly along the outline: loud bands swell, quiet ones stay thin.
        let uneven = border.iter().any(|(_, f)| {
            let max = f.profile.iter().copied().fold(0., f64::max);
            let min = f.profile.iter().copied().fold(1., f64::min);
            max - min > 0.6
        });
        assert!(uneven);
        // It ends cleared.
        assert!(border.last().unwrap().1.is_silent());
        assert!(bar.last().unwrap().is_dry());
    }

    #[test]
    fn nothing_is_sent_while_the_sink_is_busy_and_closed_windows_are_dropped() {
        let mut bands = [0f32; ALL];
        bands[0] = 0.5;
        let source = ScriptedSource {
            readings: vec![(0.5, bands); 10],
            tick: 0,
            asleep: false,
        };
        let border = RecordingBorder {
            busy: true,
            ..Default::default()
        };
        let mut app = App::<_, _, RecordingBar>::new(source, border, None, ballistics(), -45.);

        app.tick();
        assert!(app.border.frames.is_empty());

        app.border.busy = false;
        app.tick();
        assert_eq!(app.border.frames.len(), 1);

        app.border.closed = true;
        app.tick();
        assert!(!app.is_active() || app.source.is_awake());
        assert!(app.meters.is_empty());
    }

    #[test]
    fn silence_sends_nothing_and_sleeps() {
        let source = ScriptedSource {
            readings: vec![(0., [0.; ALL]); 5],
            tick: 0,
            asleep: false,
        };
        let mut app = App::new(
            source,
            RecordingBorder::default(),
            Some(RecordingBar::default()),
            ballistics(),
            -45.,
        );
        assert!(!app.tick());
        assert!(app.border.frames.is_empty());
        assert!(!app.is_active());
    }
}
