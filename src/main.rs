//! niri-vu: shows the audio level of every window that plays sound on its niri border.
//!
//! PipeWire playback streams are mapped to niri windows through their process id, walking up the
//! process tree because browsers play audio from child processes. While a mapped stream is
//! running, a passive monitor stream measures its peak level. A timer at the display rate runs
//! the level through VU/PPM-like ballistics (fast attack, slow release, falling peak hold) and
//! sends it to niri with the `SetWindowBorderLevel` action.
//!
//! The timer only runs while some window shows a level: when all levels have decayed to 0 it
//! stops, and the data thread wakes the main loop again when a monitor hears sound. When nothing
//! plays, no monitor streams exist either, and the daemon only wakes up for PipeWire and niri
//! events.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::io::{self, Read, Write};
use std::os::unix::net::{UnixDatagram, UnixStream};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;
use std::{env, fs, process};

use niri_ipc::state::{EventStreamStatePart as _, WindowsState};
use niri_ipc::{Event, Request};
use pipewire as pw;
use pw::client::{Client, ClientChangeMask, ClientInfoRef, ClientListener};
use pw::loop_::{Signal, TimerSource};
use pw::main_loop::MainLoopRc;
use pw::node::{Node, NodeChangeMask, NodeInfoRef, NodeListener, NodeState};
use pw::registry::{GlobalObject, Listener as RegistryListener, RegistryRc};
use pw::spa;
use pw::spa::support::system::IoFlags;
use pw::spa::utils::dict::DictRef;
use pw::stream::{StreamFlags, StreamListener, StreamRc};
use pw::types::ObjectType;

const USAGE: &str = "\
Usage: niri-vu [OPTIONS]

Shows the audio level of every window that plays sound on its niri border.
Needs a niri build with the SetWindowBorderLevel IPC action.

Options:
      --dry-run         Print window levels instead of sending them to niri
      --rate <HZ>       Most level updates per second, like the display refresh [default: 60]
      --floor-db <DB>   Peak level shown as an empty meter, in dBFS; peaks from there up to
                        0 dBFS fill the meter linearly in dB [default: -45]
      --attack <MS>     Rise time constant in milliseconds [default: 10]
      --release <MS>    Fall time constant in milliseconds [default: 300]
      --hold <MS>       How long the peak mark holds before falling, 0 to hide it [default: 1000]
  -h, --help            Print help
  -V, --version         Print version";

/// Media roles of short sounds that are not worth showing.
const IGNORED_ROLES: &[&str] = &["event", "a11y", "notification", "accessibility"];

/// errno of a broken connection, which PipeWire reports as a negative result.
const EPIPE: i32 = 32;

/// Smallest level change that is sent to niri.
const LEVEL_STEP: f64 = 0.01;

/// Levels below this count as silence.
const SILENCE: f64 = 0.005;

/// How long the level of the last buffer holds when no new buffer arrived, in seconds. The audio
/// quantum can be longer than a tick, which must not read as silence.
const BUFFER_HOLD: f64 = 0.2;

/// Acceleration of a falling peak mark, in levels per second squared.
const PEAK_GRAVITY: f64 = 4.;

struct Options {
    dry_run: bool,
    rate: f64,
    floor_db: f64,
    attack_ms: f64,
    release_ms: f64,
    hold_ms: f64,
}

/// Where window levels go.
enum Output {
    /// Print them to stdout.
    DryRun,
    /// Send them to niri over this non-blocking IPC connection.
    Niri {
        socket: UnixStream,
        /// Requests that niri hasn't accepted yet, kept whole so that lines never get cut.
        pending: Vec<u8>,
    },
}

/// Lets the PipeWire data thread wake the main loop when sound starts while it sleeps.
#[derive(Clone)]
struct Waker {
    /// Whether the main loop sleeps, waiting for sound.
    asleep: Arc<AtomicBool>,
    socket: Arc<UnixDatagram>,
    /// Peak sample value above which a monitor wakes the main loop.
    threshold: f32,
}

impl Waker {
    /// Called on the data thread; only does a syscall when the main loop actually sleeps.
    fn on_peak(&self, peak: f32) {
        if peak > self.threshold && self.asleep.swap(false, Ordering::AcqRel) {
            let _ = self.socket.send(&[0]);
        }
    }
}

/// A passive monitor stream connected to the output of one playback stream.
struct Monitor {
    /// Highest absolute sample value since the last tick, as `f32` bits.
    peak: Arc<AtomicU32>,
    /// Whether a buffer arrived since the last tick.
    fresh: Arc<AtomicBool>,
    /// Level measured from the last buffers, and the ticks since they arrived.
    last: Cell<(f64, u32)>,
    _listener: StreamListener<()>,
    stream: StreamRc,
}

/// A PipeWire playback stream (`Stream/Output/Audio` node).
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
    /// niri windows this stream is shown on; empty unless it is being monitored.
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

/// Ballistics of the level shown on one window.
#[derive(Default)]
struct WindowLevel {
    /// Smoothed level.
    level: f64,
    /// Peak-hold level.
    peak: f64,
    /// Ticks left before the peak starts falling.
    hold: u32,
    /// Falling speed of the peak, in levels per second.
    peak_speed: f64,
    /// Last level and peak sent to niri.
    sent: (f64, f64),
}

struct State {
    opts: Options,
    main_loop: &'static MainLoopRc,
    core: pw::core::CoreRc,
    output: Output,
    failed: bool,
    /// Requests sent to niri that it hasn't replied to yet.
    in_flight: usize,
    timer: Option<TimerSource<'static>>,
    timer_armed: bool,
    waker: Waker,
    attack: f64,
    release: f64,
    hold_ticks: u32,
    streams: HashMap<u32, PlaybackStream>,
    clients: HashMap<u32, PwClient>,
    /// The registry and its listener; replaced on a resync.
    registry: Option<(RegistryRc, RegistryListener)>,
    /// Source of binding generations.
    generation: u64,
    niri_windows: WindowsState,
    windows_by_pid: HashMap<u32, Vec<u64>>,
    levels: HashMap<u64, WindowLevel>,
}

fn main() {
    let opts = parse_args();
    if let Err(err) = run(opts) {
        eprintln!("niri-vu: {err}");
        process::exit(1);
    }
}

fn parse_args() -> Options {
    let mut opts = Options {
        dry_run: false,
        rate: 60.,
        floor_db: -45.,
        attack_ms: 10.,
        release_ms: 300.,
        hold_ms: 1000.,
    };

    fn number(args: &mut impl Iterator<Item = String>, name: &str, min: f64, max: f64) -> f64 {
        match args.next().and_then(|v| v.parse::<f64>().ok()) {
            Some(v) if (min..=max).contains(&v) => v,
            _ => {
                eprintln!("niri-vu: {name} needs a number between {min} and {max}");
                process::exit(2);
            }
        }
    }

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dry-run" => opts.dry_run = true,
            "--rate" => opts.rate = number(&mut args, "--rate", 1., 240.),
            // --floor is the name of earlier versions.
            "--floor-db" | "--floor" => opts.floor_db = number(&mut args, "--floor-db", -120., -1.),
            "--attack" => opts.attack_ms = number(&mut args, "--attack", 0., 10_000.),
            "--release" => opts.release_ms = number(&mut args, "--release", 0., 10_000.),
            "--hold" => opts.hold_ms = number(&mut args, "--hold", 0., 10_000.),
            "-h" | "--help" => {
                println!("{USAGE}");
                process::exit(0);
            }
            "-V" | "--version" => {
                println!("niri-vu {}", env!("CARGO_PKG_VERSION"));
                process::exit(0);
            }
            _ => {
                eprintln!("niri-vu: unknown argument: {arg}\n\n{USAGE}");
                process::exit(2);
            }
        }
    }

    opts
}

fn run(opts: Options) -> Result<(), Box<dyn Error>> {
    let socket_path = env::var_os("NIRI_SOCKET").ok_or("NIRI_SOCKET is not set")?;

    // Window events: the initial burst carries all windows, then changes follow.
    let mut events = UnixStream::connect(&socket_path)?;
    events.write_all(serde_json::to_string(&Request::EventStream)?.as_bytes())?;
    events.write_all(b"\n")?;

    // Actions go over their own connection, whose replies are only checked for errors.
    let (output, replies) = if opts.dry_run {
        (Output::DryRun, None)
    } else {
        let socket = UnixStream::connect(&socket_path)?;
        // Never block on niri: if it is busy, updates wait and get coalesced into newer ones.
        socket.set_nonblocking(true)?;
        let replies = socket.try_clone()?;
        let output = Output::Niri {
            socket,
            pending: Vec::new(),
        };
        (output, Some(replies))
    };

    pw::init();
    // The main loop lives until the process exits; leaking it lets loop sources be stored in
    // the state that their callbacks use.
    let main_loop: &'static MainLoopRc = Box::leak(Box::new(MainLoopRc::new(None)?));
    let context = pw::context::ContextRc::new(main_loop, None)?;
    let core = context.connect_rc(None)?;

    let _sigint = main_loop
        .loop_()
        .add_signal_local(Signal::SIGINT, move || main_loop.quit());
    let _sigterm = main_loop
        .loop_()
        .add_signal_local(Signal::SIGTERM, move || main_loop.quit());

    // The data thread wakes the main loop through this socket pair. The main loop starts asleep:
    // the timer only starts once some monitor hears sound.
    let (wake_send, wake_recv) = UnixDatagram::pair()?;
    wake_send.set_nonblocking(true)?;
    wake_recv.set_nonblocking(true)?;
    let waker = Waker {
        asleep: Arc::new(AtomicBool::new(true)),
        socket: Arc::new(wake_send),
        threshold: 10f64.powf(opts.floor_db / 20.) as f32,
    };

    let dt = 1. / opts.rate;
    let state = Rc::new(RefCell::new(State {
        attack: smoothing_coefficient(dt, opts.attack_ms),
        release: smoothing_coefficient(dt, opts.release_ms),
        hold_ticks: (opts.hold_ms / 1000. * opts.rate).round() as u32,
        opts,
        main_loop,
        core: core.clone(),
        output,
        failed: false,
        in_flight: 0,
        timer: None,
        timer_armed: false,
        waker,
        streams: HashMap::new(),
        clients: HashMap::new(),
        registry: None,
        generation: 0,
        niri_windows: WindowsState::default(),
        windows_by_pid: HashMap::new(),
        levels: HashMap::new(),
    }));

    let weak = Rc::downgrade(&state);
    let timer = main_loop.loop_().add_timer(move |_| {
        if let Some(state) = weak.upgrade() {
            state.borrow_mut().tick();
        }
    });
    state.borrow_mut().timer = Some(timer);

    let weak = Rc::downgrade(&state);
    let _wake_source = main_loop
        .loop_()
        .add_io(wake_recv, IoFlags::IN, move |socket| {
            let mut buf = [0; 16];
            while socket.recv(&mut buf).is_ok() {}
            if let Some(state) = weak.upgrade() {
                state.borrow_mut().update_timer();
            }
        });

    // Errors on objects other than the core come from bindings that went stale, such as a bind
    // that raced with the removal of its global, whose id may already belong to a new object.
    // Recover by resyncing with a fresh registry, a little later so that bursts coalesce.
    let weak = Rc::downgrade(&state);
    let resync = Rc::new(main_loop.loop_().add_timer(move |_| {
        if let Some(state) = weak.upgrade() {
            if let Err(err) = resync_registry(&state) {
                eprintln!("niri-vu: error resyncing with PipeWire: {err}");
                main_loop.quit();
            }
        }
    }));
    let lost_pipewire = Rc::new(Cell::new(false));
    let lost = lost_pipewire.clone();
    let _core_listener = core
        .add_listener_local()
        .error(move |id, _seq, res, message| {
            eprintln!("niri-vu: PipeWire error on object {id}: {message}");
            if id == pw::core::PW_ID_CORE && res == -EPIPE {
                // The connection is gone: exit with an error so that the service restarts.
                lost.set(true);
                main_loop.quit();
            } else {
                // Anything else, such as "unknown resource" for a proxy whose bind failed, is
                // not fatal.
                let delay = Some(Duration::from_millis(50));
                if let Err(err) = resync.update_timer(delay, None).into_sync_result() {
                    eprintln!("niri-vu: error scheduling a resync: {err}");
                }
            }
        })
        .register();

    connect_registry(&state)?;

    let weak = Rc::downgrade(&state);
    let buffer = RefCell::new(Vec::new());
    let _events_source = main_loop
        .loop_()
        .add_io(events, IoFlags::IN, move |socket| {
            let mut chunk = [0; 16 * 1024];
            let n = match socket.read(&mut chunk) {
                Ok(0) => {
                    eprintln!("niri-vu: niri closed the event stream");
                    main_loop.quit();
                    return;
                }
                Ok(n) => n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => return,
                Err(err) => {
                    eprintln!("niri-vu: error reading niri events: {err}");
                    main_loop.quit();
                    return;
                }
            };

            let Some(state) = weak.upgrade() else { return };
            let mut buffer = buffer.borrow_mut();
            buffer.extend_from_slice(&chunk[..n]);

            let mut windows_changed = false;
            let mut state = state.borrow_mut();
            while let Some(end) = buffer.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = buffer.drain(..=end).collect();
                // The first line is the reply to the request; events of newer niri versions that
                // this build doesn't know are skipped too.
                let Ok(event) = serde_json::from_slice::<Event>(&line) else {
                    continue;
                };
                windows_changed |= matches!(
                    event,
                    Event::WindowsChanged { .. }
                        | Event::WindowOpenedOrChanged { .. }
                        | Event::WindowClosed { .. }
                );
                state.niri_windows.apply(event);
            }
            if windows_changed {
                state.on_windows_changed();
            }
        });

    let reported = Cell::new(false);
    let weak = Rc::downgrade(&state);
    let _replies_source = replies.map(|replies| {
        main_loop
            .loop_()
            .add_io(replies, IoFlags::IN, move |socket| {
                let mut chunk = [0; 4096];
                match socket.read(&mut chunk) {
                    Ok(0) => {
                        eprintln!("niri-vu: niri closed the connection");
                        main_loop.quit();
                    }
                    Ok(n) => {
                        // Every reply is one line.
                        let replies = chunk[..n].iter().filter(|&&b| b == b'\n').count();
                        if let Some(state) = weak.upgrade() {
                            let mut state = state.borrow_mut();
                            state.in_flight = state.in_flight.saturating_sub(replies);
                        }

                        let text = String::from_utf8_lossy(&chunk[..n]);
                        if !reported.get() && text.contains("\"Err\"") {
                            reported.set(true);
                            eprintln!(
                                "niri-vu: niri rejected a request (does it support \
                             SetWindowBorderLevel?): {}",
                                text.trim()
                            );
                        }
                    }
                    Err(err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                        ) => {}
                    Err(err) => {
                        eprintln!("niri-vu: error reading niri replies: {err}");
                        main_loop.quit();
                    }
                }
            })
    });

    main_loop.run();

    let mut state = state.borrow_mut();
    state.clear_all_levels();
    state.flush_before_exit();
    // Disconnect monitors and drop proxies while the core is still alive.
    state.streams.clear();
    state.clients.clear();
    state.registry = None;
    if lost_pipewire.get() {
        return Err("lost the connection to PipeWire".into());
    }
    if state.failed {
        return Err("lost the connection to niri".into());
    }
    Ok(())
}

/// Gets the globals from a new registry, which announces all existing ones first.
fn connect_registry(state: &Rc<RefCell<State>>) -> Result<(), pw::Error> {
    let registry = state.borrow().core.get_registry_rc()?;

    let weak = Rc::downgrade(state);
    let registry_weak = registry.downgrade();
    let weak_remove = weak.clone();
    let listener = registry
        .add_listener_local()
        .global(move |global| {
            let (Some(state), Some(registry)) = (weak.upgrade(), registry_weak.upgrade()) else {
                return;
            };
            let media_class = global.props.and_then(|props| props.get("media.class"));
            match global.type_ {
                ObjectType::Node if media_class == Some("Stream/Output/Audio") => {
                    add_stream(&state, &registry, global);
                }
                ObjectType::Client => add_client(&state, &registry, global),
                _ => (),
            }
        })
        .global_remove(move |id| {
            if let Some(state) = weak_remove.upgrade() {
                state.borrow_mut().remove_global(id);
            }
        })
        .register();

    state.borrow_mut().registry = Some((registry, listener));
    Ok(())
}

/// Drops every binding and starts over from a fresh registry.
fn resync_registry(state: &Rc<RefCell<State>>) -> Result<(), pw::Error> {
    eprintln!("niri-vu: resyncing with PipeWire");
    {
        let mut state = state.borrow_mut();
        state.registry = None;
        state.clients.clear();
        let streams = std::mem::take(&mut state.streams);
        let windows: Vec<u64> = streams
            .into_values()
            .flat_map(|s| s.windows.clone())
            .collect();
        // Windows that still play show up again once their streams are bound anew; until then
        // their levels decay.
        state.release_windows(windows);
        state.update_timer();
    }
    connect_registry(state)
}

fn add_stream(state: &Rc<RefCell<State>>, registry: &RegistryRc, global: &GlobalObject<&DictRef>) {
    let proxy: Node = match registry.bind(global) {
        Ok(proxy) => proxy,
        Err(err) => {
            eprintln!("niri-vu: error binding node {}: {err}", global.id);
            return;
        }
    };

    let id = global.id;
    let generation = state.borrow_mut().next_generation();
    let weak = Rc::downgrade(state);
    let listener = proxy
        .add_listener_local()
        .info(move |info| {
            if let Some(state) = weak.upgrade() {
                state.borrow_mut().on_stream_info(id, generation, info);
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
    let mut state = state.borrow_mut();
    if let Some(old) = state.streams.insert(id, stream) {
        state.release_windows(old.windows.clone());
        state.update_timer();
    }
}

fn add_client(state: &Rc<RefCell<State>>, registry: &RegistryRc, global: &GlobalObject<&DictRef>) {
    let proxy: Client = match registry.bind(global) {
        Ok(proxy) => proxy,
        Err(err) => {
            eprintln!("niri-vu: error binding client {}: {err}", global.id);
            return;
        }
    };

    let id = global.id;
    let generation = state.borrow_mut().next_generation();
    let weak = Rc::downgrade(state);
    let listener = proxy
        .add_listener_local()
        .info(move |info| {
            if let Some(state) = weak.upgrade() {
                state.borrow_mut().on_client_info(id, generation, info);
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
    state.borrow_mut().clients.insert(id, client);
}

impl State {
    fn next_generation(&mut self) -> u64 {
        self.generation += 1;
        self.generation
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
        self.clients.remove(&id);
        if let Some(stream) = self.streams.remove(&id) {
            drop(stream.monitor);
            self.release_windows(stream.windows);
            self.update_timer();
        }
    }

    fn on_windows_changed(&mut self) {
        let mut windows_by_pid: HashMap<u32, Vec<u64>> = HashMap::new();
        for window in self.niri_windows.windows.values() {
            if let Some(pid) = window.pid.and_then(|pid| u32::try_from(pid).ok()) {
                windows_by_pid.entry(pid).or_default().push(window.id);
            }
        }
        for windows in windows_by_pid.values_mut() {
            windows.sort_unstable();
        }
        if windows_by_pid == self.windows_by_pid {
            return;
        }
        self.windows_by_pid = windows_by_pid;

        let streams: Vec<u32> = self.streams.keys().copied().collect();
        for stream in streams {
            self.sync_stream(stream);
        }
    }

    /// Starts or stops monitoring a stream according to its state and window.
    fn sync_stream(&mut self, id: u32) {
        let Some(stream) = self.streams.get(&id) else {
            return;
        };

        let windows = if stream.running && !stream.ignored {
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

        let stream = self.streams.get_mut(&id).unwrap();
        if stream.windows == windows {
            return;
        }

        if windows.is_empty() {
            stream.monitor = None;
        } else if stream.monitor.is_none() {
            let target = stream.serial.clone().unwrap_or_else(|| id.to_string());
            match create_monitor(&self.core, &target, self.waker.clone()) {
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
            if windows.is_empty() {
                String::from("stopped")
            } else {
                format!("plays on windows {windows:?}")
            }
        );

        let old = std::mem::replace(&mut stream.windows, windows);
        self.release_windows(old);
        self.update_timer();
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

    /// Lets the level of windows that no monitored stream plays on anymore decay to 0.
    fn release_windows(&mut self, windows: Vec<u64>) {
        for window in windows {
            let still_playing = self.streams.values().any(|s| s.windows.contains(&window));
            if still_playing {
                continue;
            }
            // Closed windows need no reset; others keep ticking until their level is 0.
            if !self.niri_windows.windows.contains_key(&window) {
                self.levels.remove(&window);
            }
        }
    }

    fn clear_all_levels(&mut self) {
        let windows: Vec<u64> = self.levels.keys().copied().collect();
        for window in windows {
            if self
                .levels
                .remove(&window)
                .is_some_and(|level| level.sent != (0., 0.))
            {
                self.send(window, 0., 0.);
            }
        }
    }

    /// Runs the timer only while some window shows a level or a monitor hears sound.
    fn update_timer(&mut self) {
        let monitoring = self.streams.values().any(|s| s.monitor.is_some());
        let active =
            !self.levels.is_empty() || (monitoring && !self.waker.asleep.load(Ordering::Acquire));
        if !active {
            // Let the data thread wake us up again when sound starts.
            self.waker.asleep.store(true, Ordering::Release);
        }
        if active == self.timer_armed {
            return;
        }
        let Some(timer) = &self.timer else { return };

        let interval = Duration::from_secs_f64(1. / self.opts.rate);
        let res = if active {
            timer.update_timer(Some(interval), Some(interval))
        } else {
            timer.update_timer(None, None)
        };
        if let Err(err) = res.into_sync_result() {
            eprintln!("niri-vu: error updating the timer: {err}");
        }
        self.timer_armed = active;
    }

    fn tick(&mut self) {
        let dt = 1. / self.opts.rate;
        let mut targets: HashMap<u64, f64> = HashMap::new();
        for stream in self.streams.values() {
            let Some(monitor) = &stream.monitor else {
                continue;
            };
            let (mut level, mut age) = monitor.last.get();
            if monitor.fresh.swap(false, Ordering::Relaxed) {
                let peak = f32::from_bits(monitor.peak.swap(0, Ordering::Relaxed));
                level = peak_to_level(peak, self.opts.floor_db);
                age = 0;
            } else {
                // No buffer this tick: keep the last level for a little while.
                age = age.saturating_add(1);
                if f64::from(age) * dt > BUFFER_HOLD {
                    level = 0.;
                }
            }
            monitor.last.set((level, age));
            for window in &stream.windows {
                let target = targets.entry(*window).or_default();
                *target = target.max(level);
                if level > 0. {
                    self.levels.entry(*window).or_default();
                }
            }
        }

        // If niri hasn't handled the previous updates yet, don't queue more: the levels keep
        // changing, and the latest ones go out once it catches up. This bounds the latency to one
        // round trip even when niri handles fewer updates than we could send.
        let can_send = self.flush() && self.in_flight == 0;

        let show_peak = self.hold_ticks > 0;
        let mut updates = Vec::new();
        let windows = &self.niri_windows.windows;
        self.levels.retain(|window, level| {
            if !windows.contains_key(window) {
                return false;
            }

            // Windows that stopped playing decay towards 0.
            let target = targets.get(window).copied().unwrap_or(0.);

            let coefficient = if target > level.level {
                self.attack
            } else {
                self.release
            };
            level.level += (target - level.level) * coefficient;

            if level.level >= level.peak {
                level.peak = level.level;
                level.hold = self.hold_ticks;
                level.peak_speed = 0.;
            } else if level.hold > 0 {
                level.hold -= 1;
            } else {
                level.peak_speed += PEAK_GRAVITY * dt;
                level.peak = (level.peak - level.peak_speed * dt).max(level.level);
            }

            let silent = level.level < SILENCE && (!show_peak || level.peak < SILENCE);
            let value = if silent {
                (0., 0.)
            } else {
                let round = |x: f64| (x * 1000.).round() / 1000.;
                (
                    round(level.level),
                    if show_peak { round(level.peak) } else { 0. },
                )
            };

            let (sent_level, sent_peak) = level.sent;
            let changed = (value.0 - sent_level).abs() >= LEVEL_STEP
                || (value.1 - sent_peak).abs() >= LEVEL_STEP
                || (silent && level.sent != (0., 0.));
            if changed && can_send {
                level.sent = value;
                updates.push((*window, value));
            }

            // Keep silent windows until their 0 is sent.
            !silent || level.sent != (0., 0.)
        });

        for (window, (level, peak)) in updates {
            self.send(window, level, peak);
        }
        self.flush();

        if self.levels.is_empty() {
            // Everything is silent: sleep until a monitor hears sound.
            self.waker.asleep.store(true, Ordering::Release);
        }
        self.update_timer();
    }

    /// Queues a level update; `flush()` sends it.
    fn send(&mut self, window: u64, level: f64, peak: f64) {
        match &mut self.output {
            Output::DryRun => {
                let app_id = self
                    .niri_windows
                    .windows
                    .get(&window)
                    .and_then(|w| w.app_id.as_deref())
                    .unwrap_or_default();
                println!("window {window} ({app_id}) level {level:.3} peak {peak:.3}");
            }
            Output::Niri { pending, .. } => {
                let request = serde_json::json!({
                    "Action": {
                        "SetWindowBorderLevel": { "id": window, "level": level, "peak": peak }
                    }
                });
                serde_json::to_writer(&mut *pending, &request).unwrap();
                pending.push(b'\n');
                self.in_flight += 1;
            }
        }
    }

    /// Writes as much of the queued updates as niri takes without blocking. Returns whether
    /// everything was written.
    fn flush(&mut self) -> bool {
        let Output::Niri { socket, pending } = &mut self.output else {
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
                        self.main_loop.quit();
                    }
                    pending.clear();
                    return false;
                }
            }
        }
        true
    }

    /// Sends the remaining updates, such as the final zero levels, waiting a little for niri.
    fn flush_before_exit(&mut self) {
        if let Output::Niri { socket, pending } = &mut self.output {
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
        "stream.dont-remix" => "true",
    };
    let stream = StreamRc::new(core.clone(), "niri-vu", props)?;

    let peak = Arc::new(AtomicU32::new(0));
    let peak_rt = peak.clone();
    let fresh = Arc::new(AtomicBool::new(false));
    let fresh_rt = fresh.clone();
    // Runs on the PipeWire data thread, so it only touches the atomic.
    let listener = stream
        .add_local_listener_with_user_data(())
        .process(move |stream, _| {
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
                for sample in bytes[start..end].chunks_exact(4) {
                    let sample = f32::from_ne_bytes([sample[0], sample[1], sample[2], sample[3]]);
                    max = max.max(sample.abs());
                }
            }
            // Bits of non-negative floats order like the floats themselves.
            peak_rt.fetch_max(max.to_bits(), Ordering::Relaxed);
            fresh_rt.store(true, Ordering::Relaxed);
            waker.on_peak(max);
        })
        .register()?;

    // Native rate and channels, as 32-bit floats.
    let mut audio_info = spa::param::audio::AudioInfoRaw::new();
    audio_info.set_format(spa::param::audio::AudioFormat::F32LE);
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
        peak,
        fresh,
        last: Cell::new((0., 0)),
        _listener: listener,
        stream,
    })
}

impl Drop for Monitor {
    fn drop(&mut self) {
        // Stop processing on the data thread before the listener goes away.
        let _ = self.stream.disconnect();
    }
}

/// Maps a peak sample value to a level in [0, 1] on a dB scale.
fn peak_to_level(peak: f32, floor_db: f64) -> f64 {
    if peak.is_nan() || peak <= 0. {
        return 0.;
    }
    let db = 20. * f64::from(peak).log10();
    ((db - floor_db) / -floor_db).clamp(0., 1.)
}

/// Coefficient of a one-pole smoother running every `dt` seconds.
fn smoothing_coefficient(dt: f64, time_constant_ms: f64) -> f64 {
    if time_constant_ms <= 0. {
        1.
    } else {
        1. - (-dt * 1000. / time_constant_ms).exp()
    }
}

fn read_status_field(pid: u32, field: &str) -> Option<String> {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    status
        .lines()
        .find_map(|line| line.strip_prefix(field)?.strip_prefix(':'))
        .map(|value| value.trim().to_owned())
}

fn parent_pid(pid: u32) -> Option<u32> {
    read_status_field(pid, "PPid")?.parse().ok()
}

/// Whether the process looks like it runs `binary`, by its executable or its (truncated) name.
fn process_matches(pid: u32, binary: &str) -> bool {
    let exe = fs::read_link(format!("/proc/{pid}/exe")).ok();
    if exe.is_some_and(|exe| exe.file_name().is_some_and(|name| name == binary)) {
        return true;
    }
    let Ok(comm) = fs::read_to_string(format!("/proc/{pid}/comm")) else {
        return false;
    };
    // comm is truncated to 15 bytes.
    let comm = comm.trim_end_matches('\n');
    !comm.is_empty() && binary.as_bytes().starts_with(comm.as_bytes())
}

/// Translates the pid a sandboxed process reports about itself (for example inside bubblewrap,
/// which WebKitGTK and Flatpak use) into the pids in our namespace that it may be.
fn resolve_namespaced_pid(pid: u32, binary: Option<&str>) -> Vec<u32> {
    let Some(binary) = binary.and_then(|b| b.rsplit('/').next()) else {
        return vec![pid];
    };
    if process_matches(pid, binary) {
        return vec![pid];
    }

    let Ok(entries) = fs::read_dir("/proc") else {
        return vec![pid];
    };
    let candidates: HashSet<u32> = entries
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .filter(|&candidate: &u32| {
            // NSpid lists the pid in every nested namespace, outermost first.
            read_status_field(candidate, "NSpid").is_some_and(|nspid| {
                let pids: Vec<&str> = nspid.split_whitespace().collect();
                pids.len() > 1 && pids.last().and_then(|p| p.parse().ok()) == Some(pid)
            })
        })
        .filter(|&candidate| process_matches(candidate, binary))
        .collect();

    // Several sandboxes may reuse the same inner pid; the caller decides whether they agree.
    if candidates.is_empty() {
        vec![pid]
    } else {
        candidates.into_iter().collect()
    }
}
