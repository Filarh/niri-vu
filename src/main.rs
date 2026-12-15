//! niri-vu: shows the audio of every window that plays sound on its niri border, and optionally
//! the audio of everything playing as ink blots behind a top bar.
//!
//! Structure (ports and adapters):
//! - `domain`: the pure core, spectrum analysis and the meters' ballistics.
//! - `ports`: the audio source, border sink and bar sink interfaces.
//! - `adapters`: PipeWire, niri's IPC and a layer-shell surface.
//! - `app`: one tick that reads the source once and feeds both sinks.
//! - here: command line and wiring on PipeWire's event loop.
//!
//! Everything is event-driven: when nothing plays there are no monitor streams and no timers, and
//! when monitored streams are silent the timer stops until the audio thread hears sound again.

use std::cell::{Cell, RefCell};
use std::error::Error;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;
use std::{env, process};

use pipewire as pw;
use pw::loop_::{Signal, TimerSource};
use pw::main_loop::MainLoopRc;
use pw::spa::support::system::IoFlags;

mod adapters;
mod app;
mod domain;
mod ports;

use adapters::layer_shell::{BarOptions, LayerShellBar};
use adapters::niri::{NiriBorder, NiriWindows};
use adapters::pipewire::{PipeWireSource, Waker};
use app::App;
use domain::border::Ballistics;

const USAGE: &str = "\
Usage: niri-vu [OPTIONS]

Shows the audio of every window that plays sound on its niri border: a glow whose width follows
the window's spectrum around its outline, with ink drops flung off on hits. Needs a niri build
with the SetWindowBorderLevel IPC action taking a profile and drops.

Options:
      --dry-run         Print window levels instead of sending them to niri
      --rate <HZ>       Most level updates per second, like the display refresh [default: 60]
      --floor-db <DB>   Peak level shown as an empty meter, in dBFS; peaks from there up to
                        0 dBFS fill the meter linearly in dB [default: -45]
      --attack <MS>     Rise time constant in milliseconds [default: 10]
      --release <MS>    Fall time constant in milliseconds [default: 300]
      --hold <MS>       How long the peak mark holds before falling, 0 to hide it [default: 1000]

Ink blots behind a top bar, from the same analysis (off unless --bar is given):
      --bar                 Show everything playing as ink blots on a layer behind a top bar
      --bar-height <PX>     Height of the bar [default: 34]
      --bar-margin-top <PX> Top margin of the bar [default: 6]
      --bar-margin-x <PX>   Left and right margins of the bar [default: 8]
      --bar-radius <PX>     Corner radius of the bar [default: 17]
      --bar-alpha <A>       Opacity of the ink [default: 0.8]
      --bar-fps <FPS>       Most frames per second; each one makes the compositor redo the bar's
                            background effect over the ink [default: 20]
      --bar-colors <FILE>   GTK CSS with @define-color primary, primary_container and tertiary
                            [default: ~/.config/ironbar/colors.css]
  -h, --help            Print help
  -V, --version         Print version";

/// errno of a broken connection, which PipeWire reports as a negative result.
const EPIPE: i32 = 32;

struct Options {
    dry_run: bool,
    rate: f64,
    floor_db: f64,
    attack_ms: f64,
    release_ms: f64,
    hold_ms: f64,
    bar: Option<BarOptions>,
}

type Vu = App<PipeWireSource, NiriBorder, LayerShellBar>;

/// The app and what drives it on the event loop.
struct Runtime {
    app: Vu,
    windows: NiriWindows,
    timer: Option<TimerSource<'static>>,
    timer_armed: bool,
    rate: f64,
}

impl Runtime {
    /// Ticks only while something shows or some monitor may hear sound.
    fn update_timer(&mut self) {
        let active = self.app.is_active();
        if active == self.timer_armed {
            return;
        }
        let Some(timer) = &self.timer else { return };
        let interval = Duration::from_secs_f64(1. / self.rate);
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
        bar: None,
    };
    let mut bar = false;
    let mut bar_opts = BarOptions {
        height: 34,
        margin_top: 6,
        margin_x: 8,
        radius: 17.,
        alpha: 0.8,
        fps: 20.,
        colors: env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default()
            .join(".config/ironbar/colors.css"),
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
            "--bar" => bar = true,
            "--bar-height" => bar_opts.height = number(&mut args, "--bar-height", 1., 1000.) as u32,
            "--bar-margin-top" => {
                bar_opts.margin_top = number(&mut args, "--bar-margin-top", 0., 1000.) as i32;
            }
            "--bar-margin-x" => {
                bar_opts.margin_x = number(&mut args, "--bar-margin-x", 0., 1000.) as i32;
            }
            "--bar-radius" => bar_opts.radius = number(&mut args, "--bar-radius", 0., 1000.) as f32,
            "--bar-alpha" => bar_opts.alpha = number(&mut args, "--bar-alpha", 0., 1.) as f32,
            "--bar-fps" => bar_opts.fps = number(&mut args, "--bar-fps", 1., 240.),
            "--bar-colors" => match args.next() {
                Some(path) => bar_opts.colors = path.into(),
                None => {
                    eprintln!("niri-vu: --bar-colors needs a file");
                    process::exit(2);
                }
            },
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

    if bar {
        opts.bar = Some(bar_opts);
    }
    opts
}

fn run(opts: Options) -> Result<(), Box<dyn Error>> {
    let socket_path = env::var_os("NIRI_SOCKET").ok_or("NIRI_SOCKET is not set")?;

    // Window events: the initial burst carries all windows, then changes follow.
    let mut events = UnixStream::connect(&socket_path)?;
    events.write_all(b"\"EventStream\"\n")?;

    // Border frames go over their own connection, whose replies come back on it.
    let (border, replies) = if opts.dry_run {
        (NiriBorder::dry_run(), None)
    } else {
        let socket = UnixStream::connect(&socket_path)?;
        let replies = socket.try_clone()?;
        (NiriBorder::ipc(socket)?, Some(replies))
    };

    pw::init();
    // The main loop lives until the process exits; leaking it lets loop sources be stored in
    // what their callbacks use.
    let main_loop: &'static MainLoopRc = Box::leak(Box::new(MainLoopRc::new(None)?));
    let context = pw::context::ContextRc::new(main_loop, None)?;
    let core = context.connect_rc(None)?;

    let _sigint = main_loop
        .loop_()
        .add_signal_local(Signal::SIGINT, move || main_loop.quit());
    let _sigterm = main_loop
        .loop_()
        .add_signal_local(Signal::SIGTERM, move || main_loop.quit());

    // The audio thread wakes the main loop through this socket when sound starts.
    let (waker, wake_recv) = Waker::new(10f64.powf(opts.floor_db / 20.) as f32)?;
    let source = PipeWireSource::new(core.clone(), waker, opts.bar.is_some());

    let bar = match opts.bar {
        Some(bar_opts) => Some(
            LayerShellBar::new(bar_opts).map_err(|err| format!("error creating the bar: {err}"))?,
        ),
        None => None,
    };
    let bar_fd = bar.as_ref().map(LayerShellBar::fd).transpose()?;

    let dt = 1. / opts.rate;
    let ballistics = Ballistics::new(dt, opts.attack_ms, opts.release_ms, opts.hold_ms);
    let rt = Rc::new(RefCell::new(Runtime {
        app: App::new(source, border, bar, ballistics, opts.floor_db),
        windows: NiriWindows::default(),
        timer: None,
        timer_armed: false,
        rate: opts.rate,
    }));

    let weak = Rc::downgrade(&rt);
    let timer = main_loop.loop_().add_timer(move |_| {
        let Some(rt) = weak.upgrade() else { return };
        let mut rt = rt.borrow_mut();
        rt.app.tick();
        if rt.app.border.failed {
            main_loop.quit();
        }
        rt.update_timer();
    });
    rt.borrow_mut().timer = Some(timer);

    // When monitors come or go, re-evaluate the timer once the source is done changing.
    let weak = Rc::downgrade(&rt);
    let kick = Rc::new(main_loop.loop_().add_timer(move |_| {
        if let Some(rt) = weak.upgrade() {
            rt.borrow_mut().update_timer();
        }
    }));
    let kick_timer = kick.clone();
    rt.borrow().app.source.set_on_change(Box::new(move || {
        let _ = kick_timer
            .update_timer(Some(Duration::from_millis(1)), None)
            .into_sync_result();
    }));

    let weak = Rc::downgrade(&rt);
    let _wake_source = main_loop
        .loop_()
        .add_io(wake_recv, IoFlags::IN, move |socket| {
            let mut buf = [0; 16];
            while socket.recv(&mut buf).is_ok() {}
            if let Some(rt) = weak.upgrade() {
                rt.borrow_mut().update_timer();
            }
        });

    // Without its Wayland connection the session is gone: exit with an error rather than
    // watching a dead connection.
    let lost_wayland = Rc::new(Cell::new(false));
    let lost = lost_wayland.clone();
    let weak = Rc::downgrade(&rt);
    let _bar_source = bar_fd.map(|fd| {
        main_loop.loop_().add_io(fd, IoFlags::IN, move |_| {
            let Some(rt) = weak.upgrade() else { return };
            let mut rt = rt.borrow_mut();
            let alive = rt.app.bar.as_mut().is_some_and(LayerShellBar::dispatch);
            if !alive && !lost.get() {
                lost.set(true);
                main_loop.quit();
            }
        })
    });

    // Stale PipeWire bindings recover by resyncing, a little later so that bursts coalesce.
    let weak = Rc::downgrade(&rt);
    let resync = Rc::new(main_loop.loop_().add_timer(move |_| {
        let Some(rt) = weak.upgrade() else { return };
        let result = rt.borrow().app.source.resync();
        if let Err(err) = result {
            eprintln!("niri-vu: error resyncing with PipeWire: {err}");
            main_loop.quit();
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
                let delay = Some(Duration::from_millis(50));
                if let Err(err) = resync.update_timer(delay, None).into_sync_result() {
                    eprintln!("niri-vu: error scheduling a resync: {err}");
                }
            }
        })
        .register();

    rt.borrow().app.source.connect()?;

    let weak = Rc::downgrade(&rt);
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
            let Some(rt) = weak.upgrade() else { return };
            let mut rt = rt.borrow_mut();
            if rt.windows.feed(&chunk[..n]) {
                let Runtime { app, windows, .. } = &mut *rt;
                app.border.set_windows(windows);
                app.source.set_windows(windows.by_pid());
            }
        });

    let weak = Rc::downgrade(&rt);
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
                        if let Some(rt) = weak.upgrade() {
                            rt.borrow_mut().app.border.on_replies(&chunk[..n]);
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

    let mut rt = rt.borrow_mut();
    rt.app.clear();
    rt.app.border.flush_before_exit();
    rt.app.source.shutdown();
    if lost_pipewire.get() {
        return Err("lost the connection to PipeWire".into());
    }
    if lost_wayland.get() {
        return Err("lost the Wayland connection of the bar".into());
    }
    if rt.app.border.failed {
        return Err("lost the connection to niri".into());
    }
    Ok(())
}
