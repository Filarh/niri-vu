# niri-vu

Listens to every [niri](https://github.com/niri-wm/niri) window that plays sound and tells niri
what it hears: the notes that hold on and the hits, live, which niri shows as ink behind the
window. Optionally, it also shows everything playing as sumi-e ink blots behind a top bar.

It needs a niri build whose `SetWindowBorderLevel` IPC action takes notes and hits.

## How it works

- PipeWire playback streams (`Stream/Output/Audio` nodes) are watched through the registry.
- A stream is mapped to niri windows through its process id (`application.process.id`, or the
  PipeWire client's pid), walking up the parent processes until one owns a window, since browsers
  play audio from child processes. Pids reported from inside a sandbox (bubblewrap, Flatpak) are
  translated with `/proc/*/status` `NSpid`. Notification and accessibility sounds are ignored.
- While a mapped stream is running, a passive monitor stream is linked to its output. Its data
  thread measures the peak and runs a spectrum analysis: a 1024-point FFT per channel every 512
  samples at 48 kHz, summed into 12 log-spaced bands per channel from 40 Hz to 16 kHz, with
  everything allocated up front.
- On the same thread an ear follows up to six notes at once, 47 times per second: their pitch, how
  strong they are, and when they end. It also hears low, middle and high hits. It learns what is
  loud in a song while it plays, and never looks ahead.
- A timer (30 Hz by default) sends `SetWindowBorderLevel` when some note begins, ends or changes,
  or on a hit. Every hit is sent once, also if niri was busy when it came.
- `--floor-db` (-45 dBFS by default) is the sample peak below which a stream counts as silent.
- PipeWire recycles global ids, and a bind can race with the removal of its global. Errors from
  such stale bindings are not fatal: niri-vu drops all its bindings and resyncs from a fresh
  registry. `scripts/stream-churn-test.sh` exercises this.
- Requests to niri never block: a new batch only goes out once niri has replied to the previous
  one, so if niri is busy the latest levels are sent when it catches up, with no backlog.
- The timer only runs while something sounds. Then it stops, and the data thread wakes the main
  loop again when a monitor hears sound, so paused or silent streams cost nothing either. When
  nothing plays there are no monitor streams at all: the daemon sleeps until a PipeWire or niri
  event arrives.

## Structure

Ports and adapters, in one process with one source of truth:

- `src/domain`: the pure core, with no I/O: the ear, the spectrum analysis, and what the window
  and the bar show of them. Deterministic, and unit-tested, also with recorded music
  (`tests/fixtures`).
- `src/ports.rs`: the input port `AudioSource`, and the output ports `BorderSink` and `BarSink`.
- `src/adapters`: PipeWire (one monitor and one analysis per stream), niri's IPC, and a
  layer-shell surface for the bar.
- `src/app.rs`: one tick that reads the source once and feeds both sinks.

## The bar

With `--bar`, a layer-shell surface on the bottom layer takes exactly the bar's place (anchored
to the top edge with the bar's margins and height, see `--help`) and shows the loudest of each
band across everything playing, also streams without a window, as ink blots: the bass in the
middle, the highs towards the ends, droplets splashed on hits, edges roughened by the paper,
within the bar's rounded corners. Its colors come from a GTK CSS file, ironbar's matugen
`colors.css` by default, read again whenever sound starts. Since it sits behind the bar, the
bar's background effect, such as niri's oil paint, paints over it.

It draws on the CPU into shared memory at a third of the resolution, which the compositor scales
up, only on the compositor's frame callbacks (none while the bar isn't visible), skipping
unchanged frames, and nothing at all once the ink is dry. It takes no input.

## Setup

The level meter is on by default. It is drawn outside the window like the focus ring, takes no
space in the layout, shows on every window (focused or not) and draws nothing on silent windows.
Its size and colors can be changed:

```kdl
layout {
    level-meter {
        glow-width 16
        splatter-distance 40
        low-color "#ffb3b4"
        high-color "#f2c14e"
        peak-color "#e0304a"
    }
}
```

Install the binary from the [releases](https://github.com/Filarh/niri-vu/releases) (built for
Haswell or newer) and start it with niri. The supplied service enables the border
meter. To add the ink bar, install the optional systemd drop-in shown below; both outputs
use the same PipeWire analysis in one process. The bar uses Ironbar's geometry defaults and
reloads `~/.config/ironbar/colors.css` when playback starts:

```sh
install -Dm755 niri-vu ~/.local/bin/niri-vu
install -Dm644 niri-vu.service ~/.config/systemd/user/niri-vu.service
install -Dm644 niri-vu.service.d/bar.conf ~/.config/systemd/user/niri-vu.service.d/bar.conf
systemctl --user daemon-reload
systemctl --user add-wants niri.service niri-vu.service
systemctl --user start niri-vu.service
```

The drop-in is optional; omit the `install` line to run only the border meter. To switch later,
remove or add `~/.config/systemd/user/niri-vu.service.d/bar.conf`, then run `systemctl --user daemon-reload` and `systemctl --user restart niri-vu.service`.

`niri-vu --dry-run` prints what is heard instead of sending it. See `niri-vu --help` for the
update rate and the dB floor (`--floor-db`).

## Limitations

- A process with several windows (e.g. a browser with two windows) shows the level on all of them.
- Each monitored stream shows up as a capture stream in mixers and may trigger "recording"
  indicators.

## License

GPL-3.0-or-later
