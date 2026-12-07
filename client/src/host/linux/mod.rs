//! The Linux backend for `host`: the six modules the session loop reads, with the same names
//! and the same signatures the Windows ones have, so `host/session.rs` compiles unchanged.
//!
//! Route per concern, and why:
//!
//! | concern   | X11 session                        | Wayland session                       |
//! |-----------|------------------------------------|---------------------------------------|
//! | capture   | XShmGetImage on the root window    | xdg-desktop-portal ScreenCast+PipeWire|
//! | input     | `/dev/uinput` (XTEST fallback)     | `/dev/uinput`                         |
//! | cursor    | XFixes cursor image, streamed      | not available; drawn by the viewer    |
//! | clipboard | polling the X selection            | `wl-clipboard` tools if installed     |
//! | audio     | PulseAudio/PipeWire monitor source | same                                  |
//! | displays  | `xrandr --query` + EDID from sysfs | `wlr-randr`, else one virtual output  |
//! | encoder   | ffmpeg subprocess (VA-API/NVENC/CPU)| same                                 |
//!
//! `/dev/uinput` sits *below* the display server, which is the only input route that works on
//! both X11 and Wayland without a compositor-specific extension; it needs write access to the
//! device (the `input` group, or a udev rule — see LINUX.md).

pub mod audio;
pub mod capture;
pub mod clipboard;
pub mod cursor;
pub mod desktop;
pub mod displays;
pub mod encoder;
pub mod input;
pub mod privacy;
