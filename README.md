# niri-vu

Makes the border and focus ring of every [niri](https://github.com/niri-wm/niri) window that
plays sound pulse with that window's audio level, like a VU meter.

It needs a niri build with the `SetWindowBorderLevel` IPC action and the `level-color` /
`level-gradient` border options, from the
[`window-border-level`](https://github.com/Filarh/niri/tree/window-border-level) branch.

## How it works

- PipeWire playback streams (`Stream/Output/Audio` nodes) are watched through the registry.
- A stream is mapped to niri windows through its process id (`application.process.id`, or the
  PipeWire client's pid), walking up the parent processes until one owns a window, since browsers
  play audio from child processes. Pids reported from inside a sandbox (bubblewrap, Flatpak) are
  translated with `/proc/*/status` `NSpid`. Notification and accessibility sounds are ignored.
- While a mapped stream is running, a passive monitor stream is linked to its output and its peak
  level is measured on the PipeWire data thread. A timer (30 Hz by default) smooths the level
  (fast attack, slower release, dB scale) and sends `SetWindowBorderLevel` only when the value
  changes by at least 0.02. When the stream stops, its windows are set back to 0.
- When nothing plays there are no monitor streams and no timers: the daemon sleeps until a
  PipeWire or niri event arrives.

## Setup

Configure the color the border blends towards (white by default), and enable the border if you
want to see the level on windows other than the focused one:

```kdl
layout {
    focus-ring {
        level-color "#ffffff"
    }
    border {
        on
        level-gradient from="#80ffc8" to="#ffffff" angle=45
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
update rate, dB floor and attack/release times.

## Limitations

- A process with several windows (e.g. a browser with two windows) shows the level on all of them.
- Each monitored stream shows up as a capture stream in mixers and may trigger "recording"
  indicators.

## License

GPL-3.0-or-later
