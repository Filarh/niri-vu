//! niri: its windows, from the IPC event stream, and the border sink, which sends frames with the
//! `SetWindowBorderLevel` action.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use niri_ipc::state::{EventStreamStatePart as _, WindowsState};
use niri_ipc::Event;

use super::decimal::write_decimal;
use crate::domain::border::BorderFrame;
use crate::ports::BorderSink;

/// niri's windows, kept up to date from its event stream.
#[derive(Default)]
pub struct NiriWindows {
    state: WindowsState,
    buffer: Vec<u8>,
}

impl NiriWindows {
    /// Feeds bytes read from the event stream. Returns whether the windows changed.
    pub fn feed(&mut self, bytes: &[u8]) -> bool {
        self.buffer.extend_from_slice(bytes);
        let mut changed = false;
        while let Some(end) = self.buffer.iter().position(|&b| b == b'\n') {
            // The first line is the reply to the request; events of newer niri versions that this
            // build doesn't know are skipped too.
            if let Ok(event) = serde_json::from_slice::<Event>(&self.buffer[..end]) {
                changed |= matches!(
                    event,
                    Event::WindowsChanged { .. }
                        | Event::WindowOpenedOrChanged { .. }
                        | Event::WindowClosed { .. }
                );
                self.state.apply(event);
            }
            self.buffer.drain(..=end);
        }
        changed
    }

    /// Which processes own which windows.
    pub fn by_pid(&self) -> HashMap<u32, Vec<u64>> {
        let mut by_pid: HashMap<u32, Vec<u64>> = HashMap::new();
        for window in self.state.windows.values() {
            if let Some(pid) = window.pid.and_then(|pid| u32::try_from(pid).ok()) {
                by_pid.entry(pid).or_default().push(window.id);
            }
        }
        for windows in by_pid.values_mut() {
            windows.sort_unstable();
        }
        by_pid
    }

    /// Outline length and app id of every window.
    fn outlines(&self) -> HashMap<u64, (f64, String)> {
        self.state
            .windows
            .values()
            .map(|w| {
                let (width, height) = w.layout.window_size;
                let perimeter = 2. * f64::from(width + height);
                (w.id, (perimeter, w.app_id.clone().unwrap_or_default()))
            })
            .collect()
    }
}

/// Where border frames go.
enum Output {
    /// Print them.
    DryRun,
    /// Send them over this non-blocking IPC connection.
    Ipc {
        socket: UnixStream,
        /// Requests niri hasn't taken yet, kept whole so that lines never get cut.
        pending: Vec<u8>,
        /// Requests niri hasn't replied to yet.
        in_flight: usize,
        /// Since when requests have been waiting for a reply.
        waiting_since: Option<Instant>,
    },
}

/// How long niri may leave requests unanswered before the connection counts as broken.
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);

pub struct NiriBorder {
    output: Output,
    windows: HashMap<u64, (f64, String)>,
    /// Set when the connection to niri broke.
    pub failed: bool,
    /// Set when niri closed the connection.
    pub closed: bool,
    reported: bool,
}

impl NiriBorder {
    pub fn dry_run() -> Self {
        Self {
            output: Output::DryRun,
            windows: HashMap::new(),
            failed: false,
            closed: false,
            reported: false,
        }
    }

    /// A sink sending over `socket`, which it makes non-blocking: niri replies on it.
    pub fn ipc(socket: UnixStream) -> io::Result<Self> {
        socket.set_nonblocking(true)?;
        Ok(Self {
            output: Output::Ipc {
                socket,
                pending: Vec::with_capacity(64 * 1024),
                in_flight: 0,
                waiting_since: None,
            },
            windows: HashMap::new(),
            failed: false,
            closed: false,
            reported: false,
        })
    }

    pub fn set_windows(&mut self, windows: &NiriWindows) {
        self.windows = windows.outlines();
    }

    /// Reads the replies that have come in. Only sending the next frame needs them, so they don't
    /// wake the main loop.
    fn read_replies(&mut self) {
        let mut chunk = [0; 4096];
        while let Output::Ipc {
            socket,
            in_flight: 1..,
            ..
        } = &mut self.output
        {
            match socket.read(&mut chunk) {
                Ok(0) => {
                    eprintln!("niri-vu: niri closed the connection");
                    self.closed = true;
                    return;
                }
                Ok(n) => self.on_replies(&chunk[..n]),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => (),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return,
                Err(err) => {
                    eprintln!("niri-vu: error reading niri replies: {err}");
                    self.closed = true;
                    return;
                }
            }
        }
    }

    /// Takes replies: one line each.
    fn on_replies(&mut self, bytes: &[u8]) {
        if let Output::Ipc {
            in_flight,
            waiting_since,
            ..
        } = &mut self.output
        {
            let replies = bytes.iter().filter(|&&b| b == b'\n').count();
            *in_flight = in_flight.saturating_sub(replies);
            if *in_flight == 0 {
                *waiting_since = None;
            }
        }
        if !self.reported && bytes.windows(5).any(|w| w == b"\"Err\"") {
            self.reported = true;
            eprintln!(
                "niri-vu: niri rejected a request (does it support SetWindowBorderLevel with \
                 profile and drops?): {}",
                String::from_utf8_lossy(bytes).trim()
            );
        }
    }

    /// Writes as much of the queued requests as niri takes without blocking. Returns whether
    /// everything was written.
    fn write_pending(&mut self) -> bool {
        let Output::Ipc {
            socket, pending, ..
        } = &mut self.output
        else {
            return true;
        };
        while !pending.is_empty() {
            match socket.write(pending) {
                Ok(n) => {
                    pending.drain(..n);
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => (),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return false,
                Err(err) => {
                    if !self.failed {
                        eprintln!("niri-vu: error sending to niri: {err}");
                        self.failed = true;
                    }
                    pending.clear();
                    return false;
                }
            }
        }
        true
    }

    /// Sends what is left, such as the final clears, waiting a little for niri.
    pub fn flush_before_exit(&mut self) {
        if let Output::Ipc {
            socket, pending, ..
        } = &mut self.output
        {
            if socket.set_nonblocking(false).is_ok()
                && socket
                    .set_write_timeout(Some(Duration::from_millis(500)))
                    .is_ok()
            {
                let _ = socket.write_all(pending);
            }
            pending.clear();
        }
    }
}

impl BorderSink for NiriBorder {
    fn ready(&mut self) -> bool {
        // Only queue new frames once niri has handled the previous ones: the latency stays at one
        // round trip even when niri handles fewer updates than we could send.
        self.read_replies();
        if self.closed {
            return false;
        }
        let written = self.write_pending();
        let answered = match &self.output {
            Output::DryRun => true,
            Output::Ipc {
                in_flight,
                waiting_since,
                ..
            } => {
                if waiting_since.is_some_and(|since| since.elapsed() > REPLY_TIMEOUT) {
                    if !self.failed {
                        eprintln!("niri-vu: niri hasn't replied for {REPLY_TIMEOUT:?}");
                        self.failed = true;
                    }
                    return false;
                }
                *in_flight == 0
            }
        };
        written && answered
    }

    fn perimeter(&self, window: u64) -> Option<f64> {
        self.windows.get(&window).map(|(perimeter, _)| *perimeter)
    }

    fn show(&mut self, window: u64, frame: &BorderFrame) {
        match &mut self.output {
            Output::DryRun => {
                let app_id = self.windows.get(&window).map_or("", |(_, a)| a.as_str());
                let bars: String = frame
                    .profile
                    .iter()
                    .map(|v| b" .:-=+*#"[(v * 7.).round() as usize] as char)
                    .collect();
                println!(
                    "window {window} ({app_id}) level {:.3} peak {:.3} [{bars}] drops {}",
                    frame.level, frame.peak, frame.drop_count
                );
            }
            Output::Ipc {
                pending,
                in_flight,
                waiting_since,
                ..
            } => {
                // Written by hand into the reused buffer: no allocation per frame.
                let _ = write_request(pending, window, frame);
                *in_flight += 1;
                waiting_since.get_or_insert_with(Instant::now);
            }
        }
    }

    fn flush(&mut self) {
        self.write_pending();
    }
}

fn write_request(out: &mut Vec<u8>, window: u64, frame: &BorderFrame) -> io::Result<()> {
    write!(
        out,
        r#"{{"Action":{{"SetWindowBorderLevel":{{"id":{window}"#
    )?;
    write_field(out, r#","level":"#, frame.level)?;
    write_field(out, r#","peak":"#, frame.peak)?;
    out.extend_from_slice(br#","profile":["#);
    if !frame.is_silent() {
        for (i, v) in frame.profile.iter().enumerate() {
            write_field(out, if i > 0 { "," } else { "" }, *v)?;
        }
    }
    out.extend_from_slice(br#"],"drops":["#);
    for (i, d) in frame.drops().iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        write_field(out, r#"{"position":"#, d.position)?;
        write_field(out, r#","distance":"#, d.distance)?;
        write_field(out, r#","size":"#, d.size)?;
        write_field(out, r#","alpha":"#, d.alpha)?;
        write_field(out, r#","base":"#, d.base)?;
        write_field(out, r#","neck":"#, d.neck)?;
        out.push(b'}');
    }
    out.extend_from_slice(b"]}}}\n");
    Ok(())
}

fn write_field(out: &mut Vec<u8>, before: &str, value: f64) -> io::Result<()> {
    out.extend_from_slice(before.as_bytes());
    write_decimal(out, value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::border::DropShape;

    #[test]
    fn requests_are_valid_niri_ipc_json() {
        let mut frame = BorderFrame::SILENT;
        frame.level = 0.5;
        frame.profile[3] = 0.25;
        frame.drops[0] = DropShape {
            position: 0.1,
            distance: 4.5,
            size: 2.,
            alpha: 0.8,
            base: 0.09,
            neck: 0.3,
        };
        frame.drop_count = 1;

        let mut out = Vec::new();
        write_request(&mut out, 7, &frame).unwrap();
        assert_eq!(out.last(), Some(&b'\n'));
        let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
        let action = &json["Action"]["SetWindowBorderLevel"];
        assert_eq!(action["id"], 7);
        assert_eq!(action["profile"][3], 0.25);
        assert_eq!(action["drops"][0]["neck"], 0.3);
    }

    #[test]
    fn frames_wait_for_the_reply_and_a_closed_connection_is_noticed() {
        let (ours, mut niri) = UnixStream::pair().unwrap();
        let mut border = NiriBorder::ipc(ours).unwrap();
        assert!(border.ready());
        border.show(7, &BorderFrame::SILENT);
        border.flush();
        assert!(!border.ready());
        niri.write_all(b"{\"Ok\":\"Handled\"}\n").unwrap();
        assert!(border.ready());

        border.show(7, &BorderFrame::SILENT);
        border.flush();
        drop(niri);
        assert!(!border.ready());
        assert!(border.closed && !border.failed);
    }

    #[test]
    fn silent_requests_clear_the_border() {
        let mut out = Vec::new();
        write_request(&mut out, 7, &BorderFrame::SILENT).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains(r#""level":0,"peak":0,"profile":[],"drops":[]"#),
            "{text}"
        );
    }
}
