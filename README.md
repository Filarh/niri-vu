# niri-vu

Shows a live VU meter around every [niri](https://github.com/niri-wm/niri) window that plays
sound: the lit part grows from the bottom center of the window along both sides with its audio
level, with a falling peak-hold mark.

It needs a niri build with the `SetWindowBorderLevel` IPC action and the `level-meter` layout
option, from the [`window-border-level`](https://github.com/Filarh/niri/tree/window-border-level)
branch.

## How it works

- PipeWire playback streams (`Stream/Output/Audio` nodes) are watched through the registry.
- A stream is mapped to niri windows through its process id (`application.process.id`, or the
  PipeWire client's pid), walking up the parent processes until one owns a window, since browsers
  play audio from child processes. Pids reported from inside a sandbox (bubblewrap, Flatpak) are
  translated with `/proc/*/status` `NSpid`. Notification and accessibility sounds are ignored.
- While a mapped stream is running, a passive monitor stream is linked to its output and its peak
  level is measured on the PipeWire data thread.
- The level is the sample peak on a dB scale, like a PPM: peaks from `--floor-db` (-45 dBFS by
  default) up to 0 dBFS fill the meter linearly in dB, so -13 dBFS lights about 70% of it and
  -30 dBFS about a third. The ballistics and the peak hold below work on this dB scale.
- A timer at the display rate (60 Hz by default) runs the level, on a dB scale, through VU/PPM
  ballistics: 10 ms attack, 300 ms release, and a peak-hold mark that holds for 1 s and then
  falls. It sends `SetWindowBorderLevel` at most once per tick per window, and only when the
  level or peak changes by at least 1%. When a stream stops, its windows decay smoothly to 0.
- PipeWire recycles global ids, and a bind can race with the removal of its global. Errors from
  such stale bindings are not fatal: niri-vu drops all its bindings and resyncs from a fresh
  registry. `scripts/stream-churn-test.sh` exercises this.
- Requests to niri never block: a new batch only goes out once niri has replied to the previous
  one, so if niri is busy the latest levels are sent when it catches up, with no backlog.
- The timer only runs while some window shows a level. Once everything has decayed to 0 it stops,
  and the data thread wakes the main loop again when a monitor hears sound, so paused or silent
  streams cost nothing either. When nothing plays there are no monitor streams at all: the daemon
  sleeps until a PipeWire or niri event arrives.

## Setup

The level meter is on by default. It is drawn outside the window like the focus ring, takes no
space in the layout, shows on every window (focused or not) and draws nothing on silent windows.
Its width and colors along the scale can be changed:

```kdl
layout {
    level-meter {
        width 4
        low-color "#ffb3b4"
        high-color "#f2c14e"
        peak-color "#e0304a"
    }
}
```

Install the binary from the [releases](https://github.com/Filarh/niri-vu/releases) (built for
Haswell or newer) and start it with niri:

```sh
install -Dm755 niri-vu ~/.local/bin/niri-vu
install -Dm644 niri-vu.service ~/.config/systemd/user/niri-vu.service
systemctl --user daemon-reload
systemctl --user add-wants niri.service niri-vu.service
systemctl --user start niri-vu.service
```

`niri-vu --dry-run` prints the levels instead of sending them. See `niri-vu --help` for the
update rate, dB floor (`--floor-db`), attack/release times and peak hold.

## Limitations

- A process with several windows (e.g. a browser with two windows) shows the level on all of them.
- Each monitored stream shows up as a capture stream in mixers and may trigger "recording"
  indicators.

## License

GPL-3.0-or-later
