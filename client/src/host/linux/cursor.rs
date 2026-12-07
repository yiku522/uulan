//! Cursor shape streaming.
//!
//! The viewer normally draws its own cursor, but the *host* cursor is what the user sees when the
//! remote screen has pointer effects (a link hand, a resize arrow, an I-beam). On Windows the
//! host reads the cursor bitmap and streams it; on X11 the same works through
//! `XFixesGetCursorImage`, which is a stable, simple ABI.
//!
//! On Wayland a client cannot read another client's cursor at all — the compositor owns it — so
//! nothing is sent there and the viewer draws the generic arrow it always draws when no shape has
//! arrived. That is a normal protocol outcome, not a failure: `T_CURSOR_SHAPE` simply never comes.
//!
//! Wire format, identical to the Windows host so the existing viewers work unchanged:
//!   T_CURSOR_SHAPE: u32 id, u16 hot_x, u16 hot_y, u16 w, u16 h, w*h*4 bytes BGRA (straight alpha)
//!   T_CURSOR_SET:   u32 id  (a shape that was sent before is current again)

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::time::Duration;

use super::displays::Server;

/// `scale` holds the f32 bits of stream pixels per desktop pixel; `send(type, payload)`.
pub fn run(stop: &AtomicBool, scale: &AtomicU32, send: impl Fn(u8, Vec<u8>)) {
    match super::displays::server() {
        Server::X11 => run_x11(stop, scale, send),
        Server::Wayland => {
            crate::host::log("cursor: Wayland does not expose the cursor to clients; the viewer draws its own")
        }
    }
}

fn run_x11(stop: &AtomicBool, scale: &AtomicU32, send: impl Fn(u8, Vec<u8>)) {
    if !xfixes::available() {
        crate::host::log("cursor: the X server has no XFixes extension; the viewer draws its own cursor");
        return;
    }
    let mut last = (0u32, u32::MAX);
    let mut sent: HashSet<u32> = HashSet::new();
    let mut last_id = 0u32;
    while !stop.load(Relaxed) {
        std::thread::sleep(Duration::from_millis(30));
        let Some(img) = xfixes::cursor() else { continue };
        let s = scale.load(Relaxed);
        let key = (img.serial, s);
        if key == last || img.width == 0 || img.height == 0 {
            continue;
        }
        last = key;
        let (w, h) = (img.width, img.height);
        // Scale for the stream resolution, nearest-neighbour: the shapes are tiny.
        let factor = f32::from_bits(s);
        let factor = if factor.is_finite() && factor > 0.05 { factor } else { 1.0 };
        let (tw, th) = (
            ((w as f32 * factor).round() as u32).clamp(1, 128),
            ((h as f32 * factor).round() as u32).clamp(1, 128),
        );
        let mut bgra = vec![0u8; (tw * th * 4) as usize];
        for y in 0..th {
            let sy = (y as u64 * h as u64 / th as u64) as u32;
            for x in 0..tw {
                let sx = (x as u64 * w as u64 / tw as u64) as u32;
                let px = img.pixels[(sy * w + sx) as usize];
                let di = ((y * tw + x) * 4) as usize;
                // XFixes reports ARGB in a C `unsigned long`, premultiplied; the viewer wants
                // straight-alpha BGRA, the same thing the Windows renderer produces.
                let a = ((px >> 24) & 0xff) as u32;
                let (r, g, b) = (((px >> 16) & 0xff) as u32, ((px >> 8) & 0xff) as u32, (px & 0xff) as u32);
                let un = |c: u32| if a == 0 { 0 } else { ((c * 255) / a).min(255) as u8 };
                bgra[di] = un(b);
                bgra[di + 1] = un(g);
                bgra[di + 2] = un(r);
                bgra[di + 3] = a as u8;
            }
        }
        let (hx, hy) = (
            (img.hot_x as f32 * tw as f32 / w as f32).round() as u32,
            (img.hot_y as f32 * th as f32 / h as f32).round() as u32,
        );
        let mut hash: u32 = 2_166_136_261;
        let mut mix = |v: u8| hash = (hash ^ v as u32).wrapping_mul(16_777_619);
        bgra.iter().for_each(|&b| mix(b));
        for v in [tw, th, hx, hy] {
            mix(v as u8);
            mix((v >> 8) as u8);
        }
        let id = hash.max(1);
        if id == last_id {
            continue;
        }
        last_id = id;
        let mut wtr = crate::proto::Writer::with_capacity(16 + bgra.len());
        wtr.u32(id);
        if !sent.insert(id) {
            // Sent before: the viewer already has the pixels.
            send(crate::proto::T_CURSOR_SET, wtr.0);
            continue;
        }
        wtr.u16(hx.min(tw.saturating_sub(1)) as u16)
            .u16(hy.min(th.saturating_sub(1)) as u16)
            .u16(tw as u16)
            .u16(th as u16)
            .bytes(&bgra);
        send(crate::proto::T_CURSOR_SHAPE, wtr.0);
    }
}

/// The two XFixes entry points needed, hand-declared (stable ABI since XFixes 1.0).
mod xfixes {
    use std::ffi::c_void;
    use std::sync::OnceLock;

    pub struct Cursor {
        pub serial: u32,
        pub width: u32,
        pub height: u32,
        pub hot_x: u32,
        pub hot_y: u32,
        /// ARGB per pixel, premultiplied, one C `unsigned long` each.
        pub pixels: Vec<u64>,
    }

    #[repr(C)]
    struct XFixesCursorImage {
        x: i16,
        y: i16,
        width: u16,
        height: u16,
        xhot: u16,
        yhot: u16,
        cursor_serial: u64,
        pixels: *mut u64,
        atom: u64,
        name: *mut i8,
    }

    #[link(name = "X11")]
    extern "C" {
        fn XOpenDisplay(name: *const i8) -> *mut c_void;
        fn XCloseDisplay(dpy: *mut c_void) -> i32;
        fn XFree(p: *mut c_void) -> i32;
    }

    #[link(name = "Xfixes")]
    extern "C" {
        fn XFixesQueryExtension(dpy: *mut c_void, ev: *mut i32, err: *mut i32) -> i32;
        fn XFixesGetCursorImage(dpy: *mut c_void) -> *mut XFixesCursorImage;
    }

    // One connection for the lifetime of the process: reopening it per poll would cost a round
    // trip every 30 ms.
    struct Conn {
        dpy: *mut c_void,
        ok: bool,
    }
    unsafe impl Send for Conn {}
    unsafe impl Sync for Conn {}

    fn conn() -> &'static Conn {
        static CONN: OnceLock<Conn> = OnceLock::new();
        CONN.get_or_init(|| unsafe {
            let dpy = XOpenDisplay(std::ptr::null());
            if dpy.is_null() {
                return Conn { dpy, ok: false };
            }
            let (mut ev, mut err) = (0, 0);
            Conn { dpy, ok: XFixesQueryExtension(dpy, &mut ev, &mut err) != 0 }
        })
    }

    pub fn available() -> bool {
        conn().ok
    }

    pub fn cursor() -> Option<Cursor> {
        let c = conn();
        if !c.ok {
            return None;
        }
        unsafe {
            let p = XFixesGetCursorImage(c.dpy);
            if p.is_null() {
                return None;
            }
            let img = &*p;
            let n = img.width as usize * img.height as usize;
            let px = if img.pixels.is_null() { Vec::new() } else { std::slice::from_raw_parts(img.pixels, n).to_vec() };
            let out = Cursor {
                serial: img.cursor_serial as u32,
                width: img.width as u32,
                height: img.height as u32,
                hot_x: img.xhot as u32,
                hot_y: img.yhot as u32,
                pixels: px,
            };
            XFree(p as *mut c_void);
            Some(out)
        }
    }

    #[allow(dead_code)]
    pub fn close() {
        let c = conn();
        unsafe {
            if !c.dpy.is_null() {
                XCloseDisplay(c.dpy);
            }
        }
    }
}
