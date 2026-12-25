//! The audio source on PipeWire.
//!
//! Playback streams (`Stream/Output/Audio` nodes) are watched through the registry and mapped to
//! niri windows through their process id. Every stream that is shown gets one passive monitor
//! stream, whose data thread runs the spectrum analysis and publishes the results through atomics;
//! the main loop reads them once per tick. When the app sleeps, the data thread wakes it up through
//! a socket when a monitor hears sound.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io;
use std::os::unix::net::UnixDatagram;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use pipewire as pw;
use pw::client::{Client, ClientChangeMask, ClientInfoRef, ClientListener};
use pw::node::{Node, NodeChangeMask, NodeInfoRef, NodeListener, NodeState};
use pw::registry::{GlobalObject, Listener as RegistryListener, RegistryRc};
use pw::spa;
use pw::spa::utils::dict::DictRef;
use pw::stream::{StreamFlags, StreamListener, StreamRc};
use pw::types::ObjectType;

use super::procfs::{parent_pid, resolve_namespaced_pid};
use crate::domain::ear::{Ear, Heard, Note, HITS, NOTES};
use crate::domain::spectrum::{Analyzer, ALL, CHANNELS, RATE};
use crate::ports::{AudioSource, Playing};

/// Media roles of short sounds that are not worth showing.
const IGNORED_ROLES: &[&str] = &["event", "a11y", "notification", "accessibility"];

/// How long the last buffer's levels hold when no new buffer arrived, in seconds. The audio
/// quantum can be longer than a tick, which must not read as silence.
const BUFFER_HOLD: f64 = 0.2;

/// Lets the PipeWire data thread wake the main loop when sound starts while it sleeps.
#[derive(Clone)]
pub struct Waker {
    /// Whether the main loop sleeps, waiting for sound.
    asleep: Arc<AtomicBool>,
    socket: Arc<UnixDatagram>,
    /// Peak sample value above which a monitor wakes the main loop.
    threshold: f32,
}

impl Waker {
    /// A waker whose wake-ups arrive on the returned socket. The main loop starts asleep.
    pub fn new(threshold: f32) -> io::Result<(Self, UnixDatagram)> {
        let (send, recv) = UnixDatagram::pair()?;
        send.set_nonblocking(true)?;
        recv.set_nonblocking(true)?;
        let waker = Self {
            asleep: Arc::new(AtomicBool::new(true)),
            socket: Arc::new(send),
            threshold,
        };
        Ok((waker, recv))
    }

    /// Called on the data thread; only does a syscall when the main loop actually sleeps.
    fn on_peak(&self, peak: f32) {
        if peak > self.threshold && self.asleep.swap(false, Ordering::AcqRel) {
            let _ = self.socket.send(&[0]);
        }
    }
}

/// What a monitor's data thread publishes.
struct Published {
    /// Highest absolute sample value since the last read, as `f32` bits.
    peak: AtomicU32,
    /// Whether a buffer arrived since the last read.
    fresh: AtomicBool,
    /// Highest band amplitudes since the last read, as `f32` bits.
    bands: [AtomicU32; ALL],
    /// The notes that sound now, see [`pack()`].
    notes: [AtomicU64; NOTES],
    /// Hardest hits since the last read, as `f32` bits.
    hits: [AtomicU32; HITS],
}

/// Steps per semitone and of the strength in a packed note.
const PITCH_STEPS: f32 = 256.;
const STRENGTH_STEPS: f32 = 65_535.;

/// What the ink needs of a note in one atomic, so that it's never read half written. A place
/// without a note is 0.
fn pack(note: &Option<Note>) -> u64 {
    note.map_or(0, |note| {
        let pitch = (note.pitch * PITCH_STEPS) as u16;
        let strength = (note.strength * STRENGTH_STEPS).max(1.) as u16;
        u64::from(note.id) << 32 | u64::from(pitch) << 16 | u64::from(strength)
    })
}

fn unpack(bits: u64) -> Option<Note> {
    (bits != 0).then(|| Note {
        id: (bits >> 32) as u32,
        pitch: f32::from((bits >> 16) as u16) / PITCH_STEPS,
        strength: f32::from(bits as u16) / STRENGTH_STEPS,
        ..Note::default()
    })
}

impl Published {
    fn new() -> Self {
        Self {
            peak: AtomicU32::new(0),
            fresh: AtomicBool::new(false),
            bands: std::array::from_fn(|_| AtomicU32::new(0)),
            notes: std::array::from_fn(|_| AtomicU64::new(0)),
            hits: std::array::from_fn(|_| AtomicU32::new(0)),
        }
    }

    fn hear(&self, heard: &Heard) {
        for (published, note) in self.notes.iter().zip(&heard.notes) {
            published.store(pack(note), Ordering::Relaxed);
        }
        raise(&self.hits, &heard.hits);
    }

    /// What was published since the last time.
    fn take(&self) -> Playing {
        let take = |bits: &AtomicU32| f32::from_bits(bits.swap(0, Ordering::Relaxed));
        Playing {
            peak: take(&self.peak),
            bands: std::array::from_fn(|i| take(&self.bands[i])),
            heard: Heard {
                notes: std::array::from_fn(|i| unpack(self.notes[i].load(Ordering::Relaxed))),
                hits: std::array::from_fn(|i| take(&self.hits[i])),
            },
        }
    }
}

/// Bits of non-negative floats order like the floats themselves.
fn raise(published: &[AtomicU32], values: &[f32]) {
    for (published, value) in published.iter().zip(values) {
        published.fetch_max(value.to_bits(), Ordering::Relaxed);
    }
}

/// A passive monitor stream connected to the output of one playback stream.
struct Monitor {
    published: Arc<Published>,
    /// What the last buffers brought, and the reads since they arrived.
    last: Cell<(Playing, u32)>,
    _listener: StreamListener<(Analyzer, Ear)>,
    stream: StreamRc,
}

impl Drop for Monitor {
    fn drop(&mut self) {
        // Stop processing on the data thread before the listener goes away.
        let _ = self.stream.disconnect();
    }
}

/// A PipeWire playback stream.
struct PlaybackStream {
    // Fields drop in order: the listener goes before its proxy.
    _listener: NodeListener,
    _proxy: Node,
    /// Distinguishes this binding from earlier ones of a recycled global id.
    generation: u64,
    name: String,
    serial: Option<String>,
    client: Option<u32>,
    pid: Option<u32>,
    binary: Option<String>,
    ignored: bool,
    running: bool,
    /// niri windows this stream plays on.
    windows: Vec<u64>,
    monitor: Option<Monitor>,
}

/// A PipeWire client, used as a fallback to find the process of a stream.
struct PwClient {
    _listener: ClientListener,
    _proxy: Client,
    generation: u64,
    /// The pid the client reports, which may be in another pid namespace.
    app_pid: Option<u32>,
    /// The pid of the socket peer, which is pipewire-pulse for PulseAudio clients.
    sec_pid: Option<u32>,
}

struct Inner {
    core: pw::core::CoreRc,
    registry: Option<(RegistryRc, RegistryListener)>,
    streams: HashMap<u32, PlaybackStream>,
    clients: HashMap<u32, PwClient>,
    // Registry metadata only. Clients without playback must never be bound.
    pending_clients: HashMap<u32, GlobalObject<&'static DictRef>>,
    generation: u64,
    windows_by_pid: HashMap<u32, Vec<u64>>,
    /// Monitor streams without a window too, for the bar.
    monitor_all: bool,
    waker: Waker,
    /// Called when monitors come or go, outside of any borrow of the source.
    on_change: Option<Box<dyn Fn()>>,
}

pub struct PipeWireSource {
    inner: Rc<RefCell<Inner>>,
}

impl PipeWireSource {
    pub fn new(core: pw::core::CoreRc, waker: Waker, monitor_all: bool) -> Self {
        Self {
            inner: Rc::new(RefCell::new(Inner {
                core,
                registry: None,
                streams: HashMap::new(),
                clients: HashMap::new(),
                pending_clients: HashMap::new(),
                generation: 0,
                windows_by_pid: HashMap::new(),
                monitor_all,
                waker,
                on_change: None,
            })),
        }
    }

    /// Sets what to call when monitors come or go, so that the app can start or stop ticking.
    /// It must not use the source synchronously.
    pub fn set_on_change(&self, f: Box<dyn Fn()>) {
        self.inner.borrow_mut().on_change = Some(f);
    }

    /// Gets the globals from a new registry, which announces all existing ones first.
    pub fn connect(&self) -> Result<(), pw::Error> {
        let registry = self.inner.borrow().core.get_registry_rc()?;

        let weak = Rc::downgrade(&self.inner);
        let registry_weak = registry.downgrade();
        let weak_remove = weak.clone();
        let listener = registry
            .add_listener_local()
            .global(move |global| {
                let (Some(inner), Some(registry)) = (weak.upgrade(), registry_weak.upgrade())
                else {
                    return;
                };
                let media_class = global.props.and_then(|props| props.get("media.class"));
                match global.type_ {
                    ObjectType::Node if media_class == Some("Stream/Output/Audio") => {
                        add_stream(&inner, &registry, global);
                    }
                    ObjectType::Client => {
                        let mut state = inner.borrow_mut();
                        state.clients.remove(&global.id);
                        state.pending_clients.insert(
                            global.id,
                            GlobalObject {
                                id: global.id,
                                permissions: global.permissions,
                                type_: global.type_.clone(),
                                version: global.version,
                                props: None,
                            },
                        );
                        let needed = state.streams.values().any(|s| s.client == Some(global.id));
                        drop(state);
                        if needed {
                            bind_playback_client(&inner, global.id);
                        }
                    }
                    _ => (),
                }
            })
            .global_remove(move |id| {
                if let Some(inner) = weak_remove.upgrade() {
                    inner.borrow_mut().remove_global(id);
                }
            })
            .register();

        self.inner.borrow_mut().registry = Some((registry, listener));
        Ok(())
    }

    /// Drops every binding and starts over from a fresh registry. Errors on bindings that went
    /// stale, such as a bind that raced with the removal of its global, whose id may already
    /// belong to a new object, are recovered this way.
    pub fn resync(&self) -> Result<(), pw::Error> {
        eprintln!("niri-vu: resyncing with PipeWire");
        {
            let mut inner = self.inner.borrow_mut();
            inner.registry = None;
            inner.clients.clear();
            inner.pending_clients.clear();
            inner.streams.clear();
            inner.changed();
        }
        self.connect()
    }

    /// Updates which processes own which windows.
    pub fn set_windows(&self, windows_by_pid: HashMap<u32, Vec<u64>>) {
        let mut inner = self.inner.borrow_mut();
        if inner.windows_by_pid == windows_by_pid {
            return;
        }
        inner.windows_by_pid = windows_by_pid;
        let streams: Vec<u32> = inner.streams.keys().copied().collect();
        for stream in streams {
            inner.sync_stream(stream);
        }
    }

    /// Disconnects monitors and drops proxies, while the core is still alive.
    pub fn shutdown(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.streams.clear();
        inner.clients.clear();
        inner.pending_clients.clear();
        inner.registry = None;
    }
}

impl AudioSource for PipeWireSource {
    fn read(&mut self, dt: f64, f: &mut dyn FnMut(&[u64], &Playing)) {
        let inner = self.inner.borrow();
        for stream in inner.streams.values() {
            let Some(monitor) = &stream.monitor else {
                continue;
            };
            let published = &monitor.published;
            let (mut playing, mut age) = monitor.last.get();
            if published.fresh.swap(false, Ordering::Relaxed) {
                playing = published.take();
                age = 0;
            } else {
                // No buffer since the last read: what it brought goes on for a little while, but
                // every hit counts once.
                age = age.saturating_add(1);
                playing.heard.hits = [0.; HITS];
                if f64::from(age) * dt > BUFFER_HOLD {
                    playing = Playing::default();
                }
            }
            monitor.last.set((playing, age));
            f(&stream.windows, &playing);
        }
    }

    fn is_awake(&self) -> bool {
        let inner = self.inner.borrow();
        let monitoring = inner.streams.values().any(|s| s.monitor.is_some());
        monitoring && !inner.waker.asleep.load(Ordering::Acquire)
    }

    fn sleep(&mut self) {
        self.inner
            .borrow()
            .waker
            .asleep
            .store(true, Ordering::Release);
    }
}

fn add_stream(inner: &Rc<RefCell<Inner>>, registry: &RegistryRc, global: &GlobalObject<&DictRef>) {
    let proxy: Node = match registry.bind(global) {
        Ok(proxy) => proxy,
        Err(err) => {
            eprintln!("niri-vu: error binding node {}: {err}", global.id);
            return;
        }
    };

    let id = global.id;
    let generation = inner.borrow_mut().next_generation();
    let weak = Rc::downgrade(inner);
    let listener = proxy
        .add_listener_local()
        .info(move |info| {
            if let Some(inner) = weak.upgrade() {
                inner.borrow_mut().on_stream_info(id, generation, info);
                let client = inner.borrow().streams.get(&id).and_then(|s| s.client);
                if let Some(client) = client {
                    bind_playback_client(&inner, client);
                }
            }
        })
        .register();

    let stream = PlaybackStream {
        _listener: listener,
        _proxy: proxy,
        generation,
        name: String::new(),
        serial: None,
        client: None,
        pid: None,
        binary: None,
        ignored: false,
        running: false,
        windows: Vec::new(),
        monitor: None,
    };
    // A global id seen again without its removal belongs to a new object: forget the old one.
    let mut inner = inner.borrow_mut();
    if inner.streams.insert(id, stream).is_some() {
        inner.changed();
    }
}

fn bind_playback_client(inner: &Rc<RefCell<Inner>>, id: u32) {
    let binding = {
        let mut state = inner.borrow_mut();
        let Some(global) = state.pending_clients.remove(&id) else {
            return;
        };
        let Some((registry, _)) = &state.registry else {
            return;
        };
        registry.bind(&global)
    };
    let proxy: Client = match binding {
        Ok(proxy) => proxy,
        Err(err) => {
            eprintln!("niri-vu: error binding client {id}: {err}");
            return;
        }
    };

    let generation = inner.borrow_mut().next_generation();
    let weak = Rc::downgrade(inner);
    let listener = proxy
        .add_listener_local()
        .info(move |info| {
            if let Some(inner) = weak.upgrade() {
                inner.borrow_mut().on_client_info(id, generation, info);
            }
        })
        .register();

    let client = PwClient {
        _listener: listener,
        _proxy: proxy,
        generation,
        app_pid: None,
        sec_pid: None,
    };
    inner.borrow_mut().clients.insert(id, client);
}

impl Inner {
    fn next_generation(&mut self) -> u64 {
        self.generation += 1;
        self.generation
    }

    fn changed(&self) {
        if let Some(f) = &self.on_change {
            f();
        }
    }

    fn on_stream_info(&mut self, id: u32, generation: u64, info: &NodeInfoRef) {
        // Ignore late events of an earlier binding of a recycled id.
        let Some(stream) = self
            .streams
            .get_mut(&id)
            .filter(|s| s.generation == generation)
        else {
            return;
        };

        if info.change_mask().contains(NodeChangeMask::PROPS) {
            if let Some(props) = info.props() {
                let parse = |key: &str| props.get(key).and_then(|v| v.parse::<u32>().ok());
                stream.name = props
                    .get("application.name")
                    .or_else(|| props.get("node.name"))
                    .unwrap_or_default()
                    .to_owned();
                stream.serial = props.get("object.serial").map(str::to_owned);
                stream.client = parse("client.id");
                stream.pid = parse("application.process.id");
                stream.binary = props.get("application.process.binary").map(str::to_owned);
                stream.ignored = props
                    .get("media.role")
                    .is_some_and(|role| IGNORED_ROLES.iter().any(|r| r.eq_ignore_ascii_case(role)));
            }
        }
        stream.running = matches!(info.state(), NodeState::Running);

        self.sync_stream(id);
    }

    fn on_client_info(&mut self, id: u32, generation: u64, info: &ClientInfoRef) {
        let Some(client) = self
            .clients
            .get_mut(&id)
            .filter(|c| c.generation == generation)
        else {
            return;
        };
        if !info.change_mask().contains(ClientChangeMask::PROPS) {
            return;
        }
        let Some(props) = info.props() else { return };

        let parse = |key: &str| props.get(key).and_then(|v| v.parse::<u32>().ok());
        client.app_pid = parse("application.process.id");
        client.sec_pid = parse("pipewire.sec.pid");

        let streams: Vec<u32> = self
            .streams
            .iter()
            .filter(|(_, stream)| stream.client == Some(id))
            .map(|(id, _)| *id)
            .collect();
        for stream in streams {
            self.sync_stream(stream);
        }
    }

    fn remove_global(&mut self, id: u32) {
        self.pending_clients.remove(&id);
        self.clients.remove(&id);
        if self.streams.remove(&id).is_some() {
            self.changed();
        }
    }

    /// Starts or stops monitoring a stream according to its state and windows.
    fn sync_stream(&mut self, id: u32) {
        let Some(stream) = self.streams.get(&id) else {
            return;
        };

        let audible = stream.running && !stream.ignored;
        let windows = if audible {
            let client = stream.client.and_then(|id| self.clients.get(&id));
            [
                stream.pid,
                client.and_then(|c| c.app_pid),
                client.and_then(|c| c.sec_pid),
            ]
            .into_iter()
            .flatten()
            .map(|pid| self.windows_for_pid(pid, stream.binary.as_deref()))
            .find(|windows| !windows.is_empty())
            .unwrap_or_default()
        } else {
            Vec::new()
        };
        // The bar shows everything playing, also streams without a window.
        let want_monitor = !windows.is_empty() || (self.monitor_all && audible);

        let core = self.core.clone();
        let waker = self.waker.clone();
        let stream = self.streams.get_mut(&id).unwrap();
        if stream.windows == windows && stream.monitor.is_some() == want_monitor {
            return;
        }

        if !want_monitor {
            stream.monitor = None;
        } else if stream.monitor.is_none() {
            let target = stream.serial.clone().unwrap_or_else(|| id.to_string());
            match create_monitor(&core, &target, waker) {
                Ok(monitor) => stream.monitor = Some(monitor),
                Err(err) => {
                    eprintln!("niri-vu: error monitoring stream {id}: {err}");
                    return;
                }
            }
        }

        eprintln!(
            "niri-vu: stream {id} ({}) {}",
            stream.name,
            if !windows.is_empty() {
                format!("plays on windows {windows:?}")
            } else if want_monitor {
                String::from("plays without a window")
            } else {
                String::from("stopped")
            }
        );
        stream.windows = windows;
        self.changed();
    }

    /// Finds the niri windows of a process or of its closest ancestor that has windows.
    ///
    /// A pid reported from inside a sandbox can match several of our processes (WebKitGTK gives
    /// every web process its own bubblewrap, and each one is pid 2 inside it). The match is still
    /// trusted when all of them belong to the same windows, which is the usual case: they are all
    /// children of the one app.
    fn windows_for_pid(&self, pid: u32, binary: Option<&str>) -> Vec<u64> {
        let mut found: Option<Vec<u64>> = None;
        for candidate in resolve_namespaced_pid(pid, binary) {
            let windows = self.windows_of_ancestors(candidate);
            if windows.is_empty() {
                return Vec::new();
            }
            match &found {
                Some(previous) if *previous != windows => return Vec::new(),
                _ => found = Some(windows),
            }
        }
        found.unwrap_or_default()
    }

    fn windows_of_ancestors(&self, mut pid: u32) -> Vec<u64> {
        // Bound the walk in case of a malformed process tree.
        for _ in 0..64 {
            if let Some(windows) = self.windows_by_pid.get(&pid) {
                return windows.clone();
            }
            match parent_pid(pid) {
                Some(parent) if parent > 1 => pid = parent,
                _ => break,
            }
        }
        Vec::new()
    }
}

/// Views native-endian `f32` sample bytes as samples. PipeWire maps buffers aligned; a misaligned
/// one, which would shift the channels, yields no samples.
fn as_samples(bytes: &[u8]) -> &[f32] {
    // SAFETY: every bit pattern is a valid f32, and align_to only yields aligned whole samples.
    let (head, samples, _) = unsafe { bytes.align_to::<f32>() };
    if head.is_empty() {
        samples
    } else {
        &[]
    }
}

/// Connects a passive monitor stream to the output of the playback stream `target`.
fn create_monitor(
    core: &pw::core::CoreRc,
    target: &str,
    waker: Waker,
) -> Result<Monitor, pw::Error> {
    let props = pw::properties::properties! {
        "media.type" => "Audio",
        "media.category" => "Capture",
        "media.role" => "DSP",
        "node.name" => "niri-vu",
        "node.description" => "niri-vu level meter",
        "target.object" => target,
        // Only follow the stream, never fall back or move to another node such as a microphone.
        "node.dont-fallback" => "true",
        "node.dont-reconnect" => "true",
        "node.dont-move" => "true",
        // Don't keep the graph running and don't add latency to the stream.
        "node.passive" => "true",
        "stream.monitor" => "true",
    };
    let stream = StreamRc::new(core.clone(), "niri-vu", props)?;

    let published = Arc::new(Published::new());
    let rt = published.clone();
    // Runs on the PipeWire data thread: it only touches atomics, the analyzer and the ear, which
    // don't allocate.
    let listener = stream
        .add_local_listener_with_user_data((Analyzer::new(), Ear::new()))
        .process(move |stream, (analyzer, ear)| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let mut max = 0f32;
            for data in buffer.datas_mut() {
                let chunk = data.chunk();
                let offset = chunk.offset() as usize;
                let size = chunk.size() as usize;
                let Some(bytes) = data.data() else { continue };
                let end = offset.saturating_add(size).min(bytes.len());
                let start = offset.min(end);
                let samples = as_samples(&bytes[start..end]);
                for sample in samples {
                    max = max.max(sample.abs());
                }
                analyzer.push(samples, |amplitudes| raise(&rt.bands, amplitudes));
                ear.push(samples, |heard| rt.hear(heard));
            }
            rt.peak.fetch_max(max.to_bits(), Ordering::Relaxed);
            rt.fresh.store(true, Ordering::Relaxed);
            waker.on_peak(max);
        })
        .register()?;

    // Stereo at a fixed rate, as 32-bit floats, for the analysis.
    let mut audio_info = spa::param::audio::AudioInfoRaw::new();
    audio_info.set_format(spa::param::audio::AudioFormat::F32LE);
    audio_info.set_rate(RATE);
    audio_info.set_channels(CHANNELS as u32);
    let format = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: audio_info.into(),
    };
    let format: Vec<u8> = spa::pod::serialize::PodSerializer::serialize(
        io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(format),
    )
    .map_err(|_| pw::Error::CreationFailed)?
    .0
    .into_inner();
    let format = spa::pod::Pod::from_bytes(&format).ok_or(pw::Error::CreationFailed)?;

    stream.connect(
        spa::utils::Direction::Input,
        None,
        StreamFlags::AUTOCONNECT
            | StreamFlags::MAP_BUFFERS
            | StreamFlags::RT_PROCESS
            | StreamFlags::DONT_RECONNECT,
        &mut [format],
    )?;

    Ok(Monitor {
        published,
        last: Cell::new((Playing::default(), 0)),
        _listener: listener,
        stream,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_survive_being_published() {
        let note = Note {
            id: 70_000,
            pitch: 61.5,
            strength: 0.4,
            ..Note::default()
        };
        let back = unpack(pack(&Some(note))).unwrap();
        assert_eq!((back.id, back.pitch), (70_000, 61.5));
        assert!((back.strength - 0.4).abs() < 1e-3);
        assert_eq!(unpack(pack(&None)), None);
    }

    #[test]
    fn a_hit_is_taken_once_and_a_note_for_as_long_as_it_sounds() {
        let published = Published::new();
        let mut heard = Heard::default();
        heard.notes[0] = Some(Note {
            id: 3,
            strength: 1.,
            ..Note::default()
        });
        heard.hits[2] = 0.6;
        published.hear(&heard);
        heard.hits[2] = 0.;
        published.hear(&heard);
        assert_eq!(published.take().heard.hits[2], 0.6);
        let again = published.take().heard;
        assert_eq!(again.hits[2], 0.);
        assert!(again.notes[0].is_some());
    }
}
