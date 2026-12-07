//! Keyboard and mouse injection on Linux.
//!
//! Two backends behind one `Injector`:
//!
//! * **uinput** (`/dev/uinput`): a virtual keyboard and mouse that the kernel presents to the
//!   whole system, X11 and Wayland alike. This is the one that works everywhere, including over
//!   a bare Wayland session, because it is below the display server. It needs read-write access
//!   to `/dev/uinput`: a udev rule granting the `input` group, or running as root. That is the
//!   same class of permission a remote-desktop host needs on any OS.
//! * **XTEST** (X11 only): no device node permissions, but it does nothing on Wayland and cannot
//!   reach the compositor's own shortcuts.
//!
//! Coordinates arrive from the viewer as absolute positions inside the streamed display, and
//! relative deltas for game mode, exactly as on Windows. uinput wants absolute positions in the
//! device's own pixel range, so the display rectangle is scaled onto the axis range and the
//! deltas are sent through the relative axes.

use anyhow::{Context, Result};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;

/// Linux input event codes we emit (from `linux/input-event-codes.h`).
mod code {
    pub const EV_SYN: u16 = 0x00;
    pub const EV_KEY: u16 = 0x01;
    pub const EV_REL: u16 = 0x02;
    pub const EV_ABS: u16 = 0x03;
    pub const SYN_REPORT: u16 = 0x00;
    pub const REL_X: u16 = 0x00;
    pub const REL_Y: u16 = 0x01;
    pub const REL_HWHEEL: u16 = 0x06;
    pub const REL_WHEEL: u16 = 0x08;
    pub const ABS_X: u16 = 0x00;
    pub const ABS_Y: u16 = 0x01;
    pub const BTN_LEFT: u16 = 0x110;
    pub const BTN_RIGHT: u16 = 0x111;
    pub const BTN_MIDDLE: u16 = 0x112;
    pub const BTN_SIDE: u16 = 0x113;
    pub const BTN_EXTRA: u16 = 0x114;
}

use code as c;

/// uinput ioctl numbers (from `linux/uinput.h`). `_IOW('U', n, int)` on every Linux ABI we care
/// about: 32-bit Linux and every 64-bit one.
mod ioctl {
    pub const UI_DEV_CREATE: libc::c_ulong = _iow('U' as u32, 1, 4);
    pub const UI_DEV_DESTROY: libc::c_ulong = _iow('U' as u32, 2, 4);
    pub const UI_DEV_SETUP: libc::c_ulong = _iow('U' as u32, 3, 92);
    pub const UI_ABS_SETUP: libc::c_ulong = _iow('U' as u32, 4, 24);
    pub const UI_SET_EVBIT: libc::c_ulong = _iow('U' as u32, 100, 4);
    pub const UI_SET_KEYBIT: libc::c_ulong = _iow('U' as u32, 101, 4);
    pub const UI_SET_RELBIT: libc::c_ulong = _iow('U' as u32, 102, 4);
    pub const UI_SET_ABSBIT: libc::c_ulong = _iow('U' as u32, 103, 4);

    const fn _ioc(dir: u32, ty: u32, nr: u32, size: u32) -> libc::c_ulong {
        ((dir << 30) | (ty << 8) | nr | (size << 16)) as libc::c_ulong
    }
    const fn _iow(ty: u32, nr: u32, size: u32) -> libc::c_ulong {
        _ioc(1, ty, nr, size)
    }
}

/// The uinput device description (`struct uinput_setup` from `linux/uinput.h`).
#[repr(C)]
struct UinputSetup {
    id: InputId,
    name: [u8; 80],
    ff_effects_max: u32,
}

#[repr(C)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

/// `struct input_event`: a timeval and type/code/value. The timeval is two words on both 32- and
/// 64-bit Linux.
#[repr(C)]
#[derive(Clone, Copy)]
struct InputEvent {
    sec: i64,
    usec: i64,
    kind: u16,
    code: u16,
    value: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    Uinput,
    Xtest,
}

/// Absolute pointer range reported to the kernel. 0..32767 is what a real absolute device
/// reports; the compositor maps it onto the screen.
const ABS_MAX: i32 = 32767;

pub struct Injector {
    backend: Backend,
    /// The streamed display's rectangle, for scaling viewer coordinates.
    rect: (i32, i32, i32, i32),
    device: Option<File>,
    /// Which modifier/system keys we hold down, so a session end can release them.
    down: std::sync::Mutex<std::collections::HashSet<u16>>,
    /// Told when input stops reaching the desktop (Windows reports a foreground admin window
    /// here). Linux below-the-display injection has no such blocker, so this stays unused and is
    /// kept only to match the constructor the shared session loop calls.
    #[allow(dead_code)]
    on_blocked: Box<dyn Fn(Option<&str>) + Send + Sync>,
}

impl Injector {
    pub fn new(rect: crate::host::displays::Rect, on_blocked: Box<dyn Fn(Option<&str>) + Send + Sync>) -> Self {
        let rect = (rect.left, rect.top, rect.width() as i32, rect.height() as i32);
        match Uinput::create() {
            Ok(u) => {
                crate::host::log("input: uinput virtual keyboard + mouse");
                Injector { backend: Backend::Uinput, rect, device: Some(u.file), down: Default::default(), on_blocked }
            }
            Err(e) => {
                crate::host::log(format!("input: uinput unavailable ({e:#}), falling back to XTEST"));
                Injector { backend: Backend::Xtest, rect, device: None, down: Default::default(), on_blocked }
            }
        }
    }

    pub fn backend(&self) -> Backend {
        self.backend
    }

    /// Viewer coordinates inside the streamed display -> absolute device coordinates.
    fn abs(&self, x: u16, y: u16) -> (i32, i32) {
        let (_, _, w, h) = self.rect;
        let ax = if w > 0 { (x as i32).clamp(0, w) * ABS_MAX / w } else { 0 };
        let ay = if h > 0 { (y as i32).clamp(0, h) * ABS_MAX / h } else { 0 };
        (ax, ay)
    }

    fn emit(&self, evs: &[InputEvent]) {
        if let Some(f) = self.device.as_ref() {
            let mut buf = Vec::with_capacity(evs.len() * std::mem::size_of::<InputEvent>());
            for e in evs {
                // SAFETY: InputEvent is repr(C), Copy, and fully initialised by `ev()`.
                let b = unsafe {
                    std::slice::from_raw_parts(
                        e as *const InputEvent as *const u8,
                        std::mem::size_of::<InputEvent>(),
                    )
                };
                buf.extend_from_slice(b);
            }
            let mut f = f;
            let _ = f.write_all(&buf);
        } else {
            self.emit_xtest(evs);
        }
    }

    /// XTEST fallback: only reached when uinput could not be opened. Implemented through
    /// `xdotool`, which every desktop distribution packages, so no libXtst is needed at build
    /// time. One process per event batch is not free, so it is only the fallback.
    fn emit_xtest(&self, evs: &[InputEvent]) {
        for e in evs {
            let _ = match (e.kind, e.code) {
                // Absolute moves are handled by `mouse_move` below, which keeps the position it
                // last sent so a relative click can be expressed absolutely.
                (c::EV_ABS, _) => Ok(()),
                (c::EV_REL, c::REL_X) => {
                    xdo(&["mousemove_relative", "--", &e.value.to_string(), "0"])
                }
                (c::EV_REL, c::REL_Y) => {
                    xdo(&["mousemove_relative", "--", "0", &e.value.to_string()])
                }
                (c::EV_REL, c::REL_WHEEL) => xdo(&["click", if e.value > 0 { "4" } else { "5" }]),
                (c::EV_REL, c::REL_HWHEEL) => xdo(&["click", if e.value > 0 { "6" } else { "7" }]),
                (c::EV_KEY, k) if k >= c::BTN_LEFT && k <= c::BTN_EXTRA => {
                    let btn = match k {
                        c::BTN_MIDDLE => "2",
                        c::BTN_RIGHT => "3",
                        _ => "1",
                    };
                    xdo(&[if e.value != 0 { "mousedown" } else { "mouseup" }, btn])
                }
                _ => Ok(()),
            };
        }
    }

    pub fn mouse_move(&self, x: u16, y: u16) {
        let (ax, ay) = self.abs(x, y);
        // XTEST has no absolute range: translate through the display geometry.
        if self.device.is_none() {
            let (_, _, w, h) = self.rect;
            let _ = xdo(&[
                "mousemove",
                "--sync",
                &((w - 1).max(0) as i64 * x.min(w as u16) as i64 / w.max(1) as i64).to_string(),
                &((h - 1).max(0) as i64 * y.min(h as u16) as i64 / h.max(1) as i64).to_string(),
            ]);
            return;
        }
        self.emit(&[ev(c::EV_ABS, c::ABS_X, ax), ev(c::EV_ABS, c::ABS_Y, ay), syn()]);
    }

    pub fn mouse_rel(&self, dx: i16, dy: i16) {
        self.emit(&[
            ev(c::EV_REL, c::REL_X, dx as i32),
            ev(c::EV_REL, c::REL_Y, dy as i32),
            syn(),
        ]);
    }

    pub fn button(&self, b: u8, down: bool, x: u16, y: u16, at_current: bool) {
        // Buttons are always delivered at a position: the kernel applies the press to wherever
        // the pointer is, so move first (the same order the Windows host uses).
        if !at_current {
            self.mouse_move(x, y);
        }
        let code = match b {
            0 => code::BTN_LEFT,
            1 => code::BTN_RIGHT,
            2 => code::BTN_MIDDLE,
            3 => code::BTN_SIDE,
            _ => code::BTN_EXTRA,
        };
        self.emit(&[ev(c::EV_KEY, code, if down { 1 } else { 0 }), syn()]);
    }

    pub fn scroll(&self, dx: i16, dy: i16) {
        let mut v = Vec::with_capacity(3);
        if dy != 0 {
            v.push(ev(c::EV_REL, c::REL_WHEEL, -(dy as i32) / 120));
        }
        if dx != 0 {
            v.push(ev(c::EV_REL, c::REL_HWHEEL, (dx as i32) / 120));
        }
        if v.is_empty() {
            return;
        }
        v.push(syn());
        self.emit(&v);
    }

    /// A scancode from the viewer (Windows Set 1) translated to an evdev keycode.
    pub fn key(&self, sc: u16, down: bool) {
        let Some(kc) = scancode_to_evdev(sc) else {
            return;
        };
        {
            let mut d = self.down.lock().unwrap();
            if down {
                d.insert(kc);
            } else {
                d.remove(&kc);
            }
        }
        self.emit(&[ev(c::EV_KEY, kc, if down { 1 } else { 0 }), syn()]);
    }

    /// Ctrl+V on the host's own clipboard, for the "paste the files the viewer copied" action.
    pub fn paste(&self) {
        // Left control + V, pressed and released, so the host's file manager pastes.
        let ctrl = 29; // KEY_LEFTCTRL
        let v = 47; // KEY_V
        self.emit(&[
            ev(c::EV_KEY, ctrl, 1),
            ev(c::EV_KEY, v, 1),
            syn(),
            ev(c::EV_KEY, v, 0),
            ev(c::EV_KEY, ctrl, 0),
            syn(),
        ]);
    }

    /// Releases everything still held, so a session end never leaves a stuck modifier.
    pub fn release_all(&self) {
        let held: Vec<u16> = self.down.lock().unwrap().drain().collect();
        if held.is_empty() {
            return;
        }
        let mut v: Vec<InputEvent> = held.iter().map(|&k| ev(c::EV_KEY, k, 0)).collect();
        v.push(syn());
        self.emit(&v);
    }
}

impl Drop for Injector {
    fn drop(&mut self) {
        self.release_all();
        if let Some(f) = self.device.take() {
            // SAFETY: the fd is open for the lifetime of `f`; destroying takes the number.
            unsafe {
                libc::ioctl(std::os::unix::io::AsRawFd::as_raw_fd(&f), ioctl::UI_DEV_DESTROY as _, 0);
            }
        }
    }
}

fn ev(kind: u16, code: u16, value: i32) -> InputEvent {
    InputEvent { sec: 0, usec: 0, kind, code, value }
}

fn syn() -> InputEvent {
    ev(c::EV_SYN, c::SYN_REPORT, 0)
}

fn xdo(args: &[&str]) -> std::io::Result<()> {
    std::process::Command::new("xdotool").args(args).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().map(|_| ())
}

/// Opens `/dev/uinput` and registers one device carrying both a keyboard and an absolute plus a
/// relative pointer. A single node keeps key and pointer ordering intact.
struct Uinput {
    file: File,
}

impl Uinput {
    /// Whether the device can be opened for writing (the permission check `--host-probe` does).
    pub fn accessible() -> bool {
        ["/dev/uinput", "/dev/input/uinput"]
            .iter()
            .any(|p| std::fs::OpenOptions::new().write(true).open(p).is_ok())
    }

    fn create() -> Result<Uinput> {
        let file = OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open("/dev/uinput")
            .or_else(|_| OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open("/dev/input/uinput"))
            .context("opening /dev/uinput (needs the input group or root; see README)")?;
        let fd = std::os::unix::io::AsRawFd::as_raw_fd(&file);

        unsafe {
            // Event types we produce.
            for t in [c::EV_KEY, c::EV_REL, c::EV_ABS] {
                ictl(fd, ioctl::UI_SET_EVBIT, t as libc::c_ulong)?;
            }
            // Mouse buttons.
            for b in [code::BTN_LEFT, code::BTN_RIGHT, code::BTN_MIDDLE, code::BTN_SIDE, code::BTN_EXTRA] {
                ictl(fd, ioctl::UI_SET_KEYBIT, b as libc::c_ulong)?;
            }
            // Every keyboard keycode 1..=255 (KEY_ESC..KEY_MAX covers every key a PC keyboard has).
            for k in 1..=255u16 {
                ictl(fd, ioctl::UI_SET_KEYBIT, k as libc::c_ulong)?;
            }
            for r in [code::REL_X, code::REL_Y, code::REL_WHEEL, code::REL_HWHEEL] {
                ictl(fd, ioctl::UI_SET_RELBIT, r as libc::c_ulong)?;
            }
            for a in [code::ABS_X, code::ABS_Y] {
                ictl(fd, ioctl::UI_SET_ABSBIT, a as libc::c_ulong)?;
            }

            // Absolute axis ranges (`struct uinput_abs_setup`: u16 code, u16 pad, input_absinfo).
            // 0..ABS_MAX maps the streamed display onto the pointer's full travel. Set before
            // UI_DEV_SETUP: the device is frozen at UI_DEV_CREATE.
            for axis in [code::ABS_X, code::ABS_Y] {
                let mut info = [0u8; 24];
                info[..2].copy_from_slice(&axis.to_ne_bytes());
                info[4..8].copy_from_slice(&0i32.to_ne_bytes());
                info[8..12].copy_from_slice(&ABS_MAX.to_ne_bytes());
                if libc::ioctl(fd, ioctl::UI_ABS_SETUP as _, info.as_ptr()) < 0 {
                    return Err(std::io::Error::last_os_error()).context("UI_ABS_SETUP");
                }
            }

            let mut setup = UinputSetup {
                id: InputId { bustype: 0x03, vendor: 0x1209, product: 0x0001, version: 1 },
                name: [0; 80],
                ff_effects_max: 0,
            };
            let name = b"uulan virtual input";
            setup.name[..name.len()].copy_from_slice(name);
            let r = libc::ioctl(fd, ioctl::UI_DEV_SETUP as _, &setup as *const UinputSetup);
            if r < 0 {
                return Err(std::io::Error::last_os_error()).context("UI_DEV_SETUP");
            }
            if libc::ioctl(fd, ioctl::UI_DEV_CREATE as _) < 0 {
                return Err(std::io::Error::last_os_error()).context("UI_DEV_CREATE");
            }
            Ok(Uinput { file })
        }
    }
}

unsafe fn ictl(fd: i32, req: libc::c_ulong, arg: libc::c_ulong) -> Result<()> {
    if libc::ioctl(fd, req as _, arg) < 0 {
        return Err(std::io::Error::last_os_error()).context("uinput ioctl");
    }
    Ok(())
}

/// Windows Set 1 scancode -> Linux evdev keycode. An explicit table beats arithmetic here: the
/// keyboards and the Linux keycode space do not share a base, and a silent off-by-one would
/// produce the wrong character on every key. Only codes a PC keyboard actually has are listed.
pub fn scancode_to_evdev(sc: u16) -> Option<u16> {
    // Bit 7 marks the E0 prefix (arrows, right ctrl/alt, navigation block, meta).
    let extended = sc & 0x80 != 0;
    let sc = sc & 0x7f;
    let table: &[(u16, u16)] = if extended {
        &[
            (0x1c, 96),  // KP_ENTER
            (0x1d, 97),  // RIGHTCTRL
            (0x35, 98),  // KP_DIVIDE
            (0x38, 100), // RIGHTALT
            (0x47, 102), // HOME
            (0x48, 103), // UP
            (0x49, 104), // PAGEUP
            (0x4b, 105), // LEFT
            (0x4d, 106), // RIGHT
            (0x4f, 107), // END
            (0x50, 108), // DOWN
            (0x51, 109), // PAGEDOWN
            (0x52, 110), // INSERT
            (0x53, 111), // DELETE
            (0x5b, 125), // LEFTMETA
            (0x5c, 126), // RIGHTMETA
            (0x5d, 127), // MENU
        ]
    } else {
        &[
            (0x01, 1),   // ESC
            (0x02, 2),   // 1
            (0x03, 3),   // 2
            (0x04, 4),   // 3
            (0x05, 5),   // 4
            (0x06, 6),   // 5
            (0x07, 7),   // 6
            (0x08, 8),   // 7
            (0x09, 9),   // 8
            (0x0a, 10),  // 9
            (0x0b, 11),  // 0
            (0x0c, 12),  // MINUS
            (0x0d, 13),  // EQUAL
            (0x0e, 14),  // BACKSPACE
            (0x0f, 15),  // TAB
            (0x10, 16),  // Q
            (0x11, 17),  // W
            (0x12, 18),  // E
            (0x13, 19),  // R
            (0x14, 20),  // T
            (0x15, 21),  // Y
            (0x16, 22),  // U
            (0x17, 23),  // I
            (0x18, 24),  // O
            (0x19, 25),  // P
            (0x1a, 26),  // LEFTBRACE
            (0x1b, 27),  // RIGHTBRACE
            (0x1c, 28),  // ENTER
            (0x1d, 29),  // LEFTCTRL
            (0x1e, 30),  // A
            (0x1f, 31),  // S
            (0x20, 32),  // D
            (0x21, 33),  // F
            (0x22, 34),  // G
            (0x23, 35),  // H
            (0x24, 36),  // J
            (0x25, 37),  // K
            (0x26, 38),  // L
            (0x27, 39),  // SEMICOLON
            (0x28, 40),  // APOSTROPHE
            (0x29, 41),  // GRAVE
            (0x2a, 42),  // LEFTSHIFT
            (0x2b, 43),  // BACKSLASH
            (0x2c, 44),  // Z
            (0x2d, 45),  // X
            (0x2e, 46),  // C
            (0x2f, 47),  // V
            (0x30, 48),  // B
            (0x31, 49),  // N
            (0x32, 50),  // M
            (0x33, 51),  // COMMA
            (0x34, 52),  // DOT
            (0x35, 53),  // SLASH
            (0x36, 54),  // RIGHTSHIFT
            (0x37, 55),  // KPASTERISK
            (0x38, 56),  // LEFTALT
            (0x39, 57),  // SPACE
            (0x3a, 58),  // CAPSLOCK
            (0x3b, 59),  // F1
            (0x3c, 60),  // F2
            (0x3d, 61),  // F3
            (0x3e, 62),  // F4
            (0x3f, 63),  // F5
            (0x40, 64),  // F6
            (0x41, 65),  // F7
            (0x42, 66),  // F8
            (0x43, 67),  // F9
            (0x44, 68),  // F10
            (0x45, 69),  // NUMLOCK
            (0x46, 70),  // SCROLLLOCK
            (0x47, 71),  // KP7
            (0x48, 72),  // KP8
            (0x49, 73),  // KP9
            (0x4a, 74),  // KPMINUS
            (0x4b, 75),  // KP4
            (0x4c, 76),  // KP5
            (0x4d, 77),  // KP6
            (0x4e, 78),  // KPPLUS
            (0x4f, 79),  // KP1
            (0x50, 80),  // KP2
            (0x51, 81),  // KP3
            (0x52, 82),  // KP0
            (0x53, 83),  // KPDOT
            (0x56, 86),  // 102ND
            (0x57, 87),  // F11
            (0x58, 88),  // F12
        ]
    };
    table.iter().find(|(k, _)| *k == sc).map(|(_, v)| *v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_and_shift() {
        assert_eq!(scancode_to_evdev(0x1e), Some(30)); // A
        assert_eq!(scancode_to_evdev(0x2a), Some(42)); // LSHIFT
        assert_eq!(scancode_to_evdev(0x39), Some(57)); // SPACE
        assert_eq!(scancode_to_evdev(0x1c), Some(28)); // ENTER
    }

    #[test]
    fn extended_keys() {
        assert_eq!(scancode_to_evdev(0x9d), Some(97)); // RIGHTCTRL
        assert_eq!(scancode_to_evdev(0xcb), Some(105)); // LEFT arrow
        assert_eq!(scancode_to_evdev(0xd3), Some(111)); // DELETE
    }

    #[test]
    fn unknown_is_dropped() {
        assert_eq!(scancode_to_evdev(0x7f), None);
    }

    #[test]
    fn absolute_scaling() {
        let inj = Injector { backend: Backend::Uinput, rect: (0, 0, 1920, 1080), device: None, down: Default::default() };
        assert_eq!(inj.abs(0, 0), (0, 0));
        assert_eq!(inj.abs(1920, 1080), (ABS_MAX, ABS_MAX));
        assert_eq!(inj.abs(960, 540), (ABS_MAX / 2, ABS_MAX / 2));
    }
}

/// Which injection route this process would take, for `--host-probe`. Opening uinput for real
/// would create a device that then has to be destroyed, so the probe only checks access.
pub fn describe() -> String {
    if Uinput::accessible() {
        "/dev/uinput virtual device (X11 and Wayland)".into()
    } else if which_xdotool() {
        "xdotool subprocess (X11 only): add this user to the 'input' group for the fast path".into()
    } else {
        "none: make /dev/uinput writable (udev rule or the 'input' group) or install xdotool".into()
    }
}

fn which_xdotool() -> bool {
    std::process::Command::new("xdotool")
        .arg("version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}
