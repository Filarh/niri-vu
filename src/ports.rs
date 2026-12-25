//! Ports: how the application core talks to the outside world. The adapters in `adapters`
//! implement them for PipeWire, niri's IPC and a layer-shell surface; tests implement them with
//! fakes.

use crate::domain::bar::BarFrame;
use crate::domain::border::BorderFrame;
use crate::domain::ear::Heard;
use crate::domain::spectrum::Amplitudes;

/// What an audible stream plays.
#[derive(Clone, Copy, Default)]
pub struct Playing {
    /// Peak sample value since the last read.
    pub peak: f32,
    /// Band amplitudes since the last read.
    pub bands: Amplitudes,
    /// The notes that sound now, and the hits since the last read.
    pub heard: Heard,
}

/// Input port: the audio that is playing.
pub trait AudioSource {
    /// Calls `f` for every audible stream with the windows it plays on (maybe none). `dt` is the
    /// time since the last read.
    fn read(&mut self, dt: f64, f: &mut dyn FnMut(&[u64], &Playing));

    /// Whether some stream may be playing sound right now, so that the app should keep reading.
    fn is_awake(&self) -> bool;

    /// The app saw only silence: from now on, the source only wakes it up when sound starts.
    fn sleep(&mut self);
}

/// Output port: window borders.
pub trait BorderSink {
    /// Whether the sink takes new frames now; false while earlier ones are still pending, so
    /// that frames never queue up.
    fn ready(&mut self) -> bool;

    /// Whether the window is still there.
    fn has(&self, window: u64) -> bool;

    fn show(&mut self, window: u64, frame: &BorderFrame);

    /// Sends what `show` queued.
    fn flush(&mut self);
}

/// Output port: the bar.
pub trait BarSink {
    /// Shows a frame. The sink draws it when it can (when the bar is visible and ready for a
    /// frame) and skips it when nothing changed.
    fn show(&mut self, frame: &BarFrame);
}
