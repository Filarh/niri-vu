//! Ports: how the application core talks to the outside world. The adapters in `adapters`
//! implement them for PipeWire, niri's IPC and a layer-shell surface; tests implement them with
//! fakes.

use crate::domain::bar::BarFrame;
use crate::domain::border::BorderFrame;
use crate::domain::spectrum::Amplitudes;

/// Input port: the audio that is playing.
pub trait AudioSource {
    /// Calls `f` for every audible stream with the windows it plays on (maybe none), its peak
    /// sample value and its band amplitudes since the last read. `dt` is the time since then.
    fn read(&mut self, dt: f64, f: &mut dyn FnMut(&[u64], f32, &Amplitudes));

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

    /// Length of a window's outline in logical pixels, or `None` once the window is gone.
    fn perimeter(&self, window: u64) -> Option<f64>;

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
