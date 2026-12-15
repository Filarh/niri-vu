//! Adapters: the ports implemented for PipeWire (audio), niri's IPC (window borders) and a
//! layer-shell surface (the bar).

pub mod layer_shell;
pub mod niri;
pub mod pipewire;
mod procfs;
