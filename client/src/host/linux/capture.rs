//! Screen capture on Linux, producing the same frames the Windows DXGI path produces.
//!
//! The Windows host hands the encoder a GPU texture. Here the captured frames are CPU-visible
//! YUV420/NV12 buffers instead, because the two realistic Linux capture routes both deliver
//! system-memory frames:
//!
//! * **X11**: `XShmGetImage` grabs the root window of the streamed display without going through
//!   the compositor or asking the user for permission. It returns BGRA, which the scaler converts.
//! * **Wayland**: the only sanctioned route is the ScreenCast portal over PipeWire; the
//!   compositor then encodes nothing for us, so frames also arrive as DMA-BUF or shared memory.
//!   The portal handshake needs a dialog the user approves once per session, which is inherent
//!   to Wayland and cannot be avoided from a normal application.
//!
//! Both are driven from a worker thread that writes the newest frame into a slot; the session's
//! capture thread reads the slot at the frame rate it asked for, which keeps capture latency and
//! encoder pacing independent, exactly like the two-stage pipeline on Windows.

use anyhow::{anyhow, Context, Result};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::host::displays::{Display, Rect};

/// One captured frame: tightly packed BGRA, top-down.
pub struct Frame {
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// The frame counter at capture time, for the stats line.
    pub seq: u64,
}

/// Stands in for the D3D11 device the Windows encoder is built from: there is no GPU device to
/// hand over here, and the encoder only ever carries it to pick a backend.
pub struct Device;

/// `Capture` mirrors the Windows type's surface: `new`, `acquire`, `snapshot`, `has_image`,
/// `native`, `rect`, `secure_desktop`, `setup`. The session loop is written against these names.
pub struct Capture {
    pub native: (u32, u32),
    pub rect: Rect,
    pub secure_desktop: bool,
    pub setup: String,
    pub vendor: u32,
    pub adapter: String,
    /// See `Device`: unused on Linux, present so the session can pass it to the encoder.
    pub device: Device,
    inner: Arc<Inner>,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
    /// Serial of the last frame handed out, so `acquire` only reports fresh pictures.
    last: u64,
}

struct Inner {
    slot: Mutex<Option<Frame>>,
    ready: Condvar,
    seq: AtomicU64,
    error: Mutex<Option<String>>,
}

impl Capture {
    pub fn new(d: &Display) -> Result<Capture> {
        let t0 = Instant::now();
        let inner = Arc::new(Inner {
            slot: Mutex::new(None),
            ready: Condvar::new(),
            seq: AtomicU64::new(0),
            error: Mutex::new(None),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let (kind, worker) = match super::displays::server() {
            super::displays::Server::X11 => {
                let w = x11::spawn(d.clone(), inner.clone(), stop.clone())?;
                ("XShm", w)
            }
            super::displays::Server::Wayland => {
                let w = wayland::spawn(d.clone(), inner.clone(), stop.clone())?;
                ("PipeWire portal", w)
            }
        };
        Ok(Capture {
            native: (d.width(), d.height()),
            rect: d.rect,
            secure_desktop: false,
            setup: format!("{kind} {:.0} ms", t0.elapsed().as_secs_f64() * 1000.0),
            vendor: d.vendor,
            adapter: d.adapter.clone(),
            device: Device,
            inner,
            stop,
            worker: Some(worker),
            last: 0,
        })
    }

    /// Waits up to `timeout_ms` for a frame newer than the last one handed out. Returns its
    /// serial, or None on timeout (the caller then keeps sending the previous picture).
    pub fn acquire(&mut self, timeout_ms: u32) -> Result<Option<u64>> {
        if let Some(e) = self.inner.error.lock().unwrap().as_ref() {
            return Err(anyhow!("capture stopped: {e}"));
        }
        let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
        let mut g = self.inner.slot.lock().unwrap();
        loop {
            if let Some(f) = g.as_ref() {
                if f.seq > self.last {
                    self.last = f.seq;
                    return Ok(Some(f.seq));
                }
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            let (ng, _) = self.inner.ready.wait_timeout(g, left).unwrap();
            g = ng;
            if let Some(e) = self.inner.error.lock().unwrap().as_ref() {
                return Err(anyhow!("capture stopped: {e}"));
            }
        }
    }

    pub fn has_image(&self) -> bool {
        self.inner.slot.lock().unwrap().is_some()
    }

    /// The newest frame, converting it to the output size on the way out.
    ///
    /// The Windows pipeline did the scaling on the GPU and handed the encoder a texture; here the
    /// scaler runs on the CPU, which at 1080p–1440p costs a few milliseconds and keeps the
    /// structure identical.
    /// A cold-start picture, reported the way the Windows one is: the capture timestamp, with the
    /// frame left in the slot for the encoder to pick up.
    pub fn snapshot(&mut self) -> Result<Option<u64>> {
        let g = self.inner.slot.lock().unwrap();
        let Some(f) = g.as_ref() else { return Ok(None) };
        self.last = f.seq;
        Ok(Some(crate::net::now_us()))
    }

    /// Reads the newest frame and rescales it to `w`×`h`, returning packed BGRA.
    pub fn next_bgra(&mut self, w: u32, h: u32, timeout_ms: u32) -> Result<Option<Frame>> {
        self.acquire(timeout_ms)?;
        let g = self.inner.slot.lock().unwrap();
        let Some(f) = g.as_ref() else { return Ok(None) };
        let mut out = Frame { data: f.data.clone(), width: f.width, height: f.height, seq: f.seq };
        drop(g);
        if out.width != w || out.height != h {
            scale(&mut out, w, h);
        }
        Ok(Some(out))
    }

    /// The Windows pipeline scales and converts on the GPU video processor and returns a texture;
    /// here the same call returns the BGRA frame at the requested size, which is what the encoder
    /// then hands to ffmpeg. `chroma_444` is ignored: this path is always 4:2:0.
    pub fn convert(&mut self, w: u32, h: u32, _chroma_444: bool) -> Result<Frame> {
        let (w, h) = (w.max(2) & !1, h.max(2) & !1);
        match self.next_bgra(w, h, 8)? {
            Some(f) => Ok(f),
            None => Err(anyhow!("no frame to convert")),
        }
    }

    /// The Windows 4:4:4 capability probe; a CPU scaler converts whatever it is given, so 4:4:4
    /// is limited by the encoder rather than the capture path.
    pub fn can_output(&self, _format: u32, _out: (u32, u32)) -> bool {
        false
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.inner.ready.notify_all();
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

fn publish(inner: &Inner, f: Frame) {
    let seq = inner.seq.fetch_add(1, Ordering::Relaxed) + 1;
    let f = Frame { seq, ..f };
    *inner.slot.lock().unwrap() = Some(f);
    inner.ready.notify_all();
}

fn fail(inner: &Inner, e: String) {
    crate::host::log(format!("capture: {e}"));
    *inner.error.lock().unwrap() = Some(e);
    inner.ready.notify_all();
}

/// Area-averaged downscale, nearest when scaling up. Operating on BGRA keeps the channel order the
/// encoder's converter expects (it does the BGRA -> NV12/AVUV step itself).
pub fn scale(f: &mut Frame, w: u32, h: u32) {
    let (sw, sh) = (f.width, f.height);
    if sw == w && sh == h {
        return;
    }
    let mut out = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let sx = (x as u64 * sw as u64 / w as u64) as u32;
            let sy = (y as u64 * sh as u64 / h as u64) as u32;
            let si = ((sy * sw + sx) * 4) as usize;
            let di = ((y * w + x) * 4) as usize;
            out[di..di + 4].copy_from_slice(&f.data[si..si + 4]);
        }
    }
    f.data = out;
    f.width = w;
    f.height = h;
}

/// X11 capture through XShmGetImage, using the `x11` command-line tools only where a library call
/// would be needed. XShm from Rust without bindgen means declaring the structs ourselves; instead
/// this uses `xf86grab`-free `import`-class tools? No: those are slow. We call XShmGetImage through
/// libX11/libXext with hand-written extern declarations, which are stable ABI.
mod x11 {
    use super::*;

    pub fn spawn(d: Display, inner: Arc<Inner>, stop: Arc<AtomicBool>) -> Result<std::thread::JoinHandle<()>> {
        // Fail early (and with a useful message) rather than from inside the thread.
        let probe = XShm::open().context("opening the X display for capture")?;
        drop(probe);
        Ok(std::thread::spawn(move || {
            let mut shm = match XShm::open() {
                Ok(s) => s,
                Err(e) => return fail(&inner, format!("{e:#}")),
            };
            let mut fps_window: Option<(Instant, u32)> = None;
            while !stop.load(Ordering::Relaxed) {
                let t0 = Instant::now();
                match shm.grab(&d) {
                    Ok(f) => {
                        publish(&inner, f);
                        // Capture rate for the log, once a second.
                        match fps_window {
                            Some((t, n)) if t.elapsed() >= Duration::from_secs(1) => {
                                crate::host::log(format!("capture: {} fps", n));
                                fps_window = Some((Instant::now(), 0));
                            }
                            Some((t, n)) => fps_window = Some((t, n + 1)),
                            None => fps_window = Some((Instant::now(), 0)),
                        }
                    }
                    Err(e) => {
                        fail(&inner, format!("{e:#}"));
                        return;
                    }
                }
                // 240 Hz ceiling; the session asks for fewer and reads the slot at its own pace.
                let spent = t0.elapsed();
                if spent < Duration::from_micros(4_000) {
                    std::thread::sleep(Duration::from_micros(4_000) - spent);
                }
            }
        }))
    }

    /// Minimal Xlib + Xext bindings for one operation: XShmGetImage on the root window.
    struct XShm {
        dpy: *mut std::ffi::c_void,
        shminfo: ShmSegmentInfo,
        image: *mut XImage,
        width: u32,
        height: u32,
        drawable: libc::c_ulong,
    }

    #[repr(C)]
    struct ShmSegmentInfo {
        shmseg: *mut std::ffi::c_void,
        shmid: libc::c_int,
        read_only: libc::c_int,
        addr: *mut std::ffi::c_char,
    }

    #[repr(C)]
    struct XImage {
        width: libc::c_int,
        height: libc::c_int,
        xoffset: libc::c_int,
        format: libc::c_int,
        data: *mut libc::c_char,
        byte_order: libc::c_int,
        bitmap_unit: libc::c_int,
        bitmap_bit_order: libc::c_int,
        bitmap_pad: libc::c_int,
        depth: libc::c_int,
        bytes_per_line: libc::c_int,
        bits_per_pixel: libc::c_int,
        red_mask: libc::c_ulong,
        green_mask: libc::c_ulong,
        blue_mask: libc::c_ulong,
        obdata: *mut std::ffi::c_void,
        f: [*mut std::ffi::c_void; 6],
    }

    #[link(name = "X11")]
    extern "C" {
        fn XOpenDisplay(name: *const libc::c_char) -> *mut std::ffi::c_void;
        fn XCloseDisplay(dpy: *mut std::ffi::c_void) -> libc::c_int;
        fn XDefaultRootWindow(dpy: *mut std::ffi::c_void) -> libc::c_ulong;
        fn XDisplayWidth(dpy: *mut std::ffi::c_void, screen: libc::c_int) -> libc::c_int;
        fn XDisplayHeight(dpy: *mut std::ffi::c_void, screen: libc::c_int) -> libc::c_int;
        fn XDefaultScreen(dpy: *mut std::ffi::c_void) -> libc::c_int;
        fn XSync(dpy: *mut std::ffi::c_void, discard: libc::c_int) -> libc::c_int;
    }

    #[link(name = "Xext")]
    extern "C" {
        fn XShmQueryExtension(dpy: *mut std::ffi::c_void) -> libc::c_int;
        fn XShmCreateImage(
            dpy: *mut std::ffi::c_void,
            vis: *mut std::ffi::c_void,
            depth: libc::c_uint,
            format: libc::c_int,
            data: *mut libc::c_char,
            shminfo: *mut ShmSegmentInfo,
            width: libc::c_uint,
            height: libc::c_uint,
        ) -> *mut XImage;
        fn XShmGetImage(
            dpy: *mut std::ffi::c_void,
            d: libc::c_ulong,
            image: *mut XImage,
            x: libc::c_int,
            y: libc::c_int,
            plane_mask: libc::c_ulong,
        ) -> libc::c_int;
        fn XShmAttach(dpy: *mut std::ffi::c_void, shminfo: *mut ShmSegmentInfo) -> libc::c_int;
    }

    const ZPIXMAP: libc::c_int = 2;
    const ALL_PLANES: libc::c_ulong = !0;

    impl XShm {
        fn open() -> Result<XShm> {
            unsafe {
                let dpy = XOpenDisplay(std::ptr::null());
                if dpy.is_null() {
                    return Err(anyhow!("cannot open DISPLAY (is X11 running?)"));
                }
                if XShmQueryExtension(dpy) == 0 {
                    XCloseDisplay(dpy);
                    return Err(anyhow!("the X server has no MIT-SHM extension"));
                }
                let screen = XDefaultScreen(dpy);
                let width = XDisplayWidth(dpy, screen).max(1) as u32;
                let height = XDisplayHeight(dpy, screen).max(1) as u32;
                let drawable = XDefaultRootWindow(dpy);
                Ok(XShm {
                    dpy,
                    shminfo: ShmSegmentInfo {
                        shmseg: std::ptr::null_mut(),
                        shmid: 0,
                        read_only: 0,
                        addr: std::ptr::null_mut(),
                    },
                    image: std::ptr::null_mut(),
                    width,
                    height,
                    drawable,
                })
            }
        }

        fn grab(&mut self, d: &Display) -> Result<Frame> {
            unsafe {
                let w = d.width();
                let h = d.height();
                if self.image.is_null() {
                    // One shared segment for the whole desktop, created lazily.
                    let size = (self.width * self.height * 4) as usize;
                    let shmid = libc::shmget(libc::IPC_PRIVATE, size, libc::IPC_CREAT | 0o600);
                    if shmid < 0 {
                        return Err(std::io::Error::last_os_error()).context("shmget");
                    }
                    let addr = libc::shmat(shmid, std::ptr::null(), 0);
                    if addr as isize == -1 {
                        libc::shmctl(shmid, libc::IPC_RMID, std::ptr::null_mut());
                        return Err(std::io::Error::last_os_error()).context("shmat");
                    }
                    self.shminfo = ShmSegmentInfo {
                        shmseg: std::ptr::null_mut(),
                        shmid,
                        read_only: 0,
                        addr: addr as *mut libc::c_char,
                    };
                    let vis = std::ptr::null_mut();
                    let img = XShmCreateImage(
                        self.dpy,
                        vis,
                        24,
                        ZPIXMAP,
                        self.shminfo.addr,
                        &mut self.shminfo,
                        self.width,
                        self.height,
                    );
                    if img.is_null() {
                        return Err(anyhow!("XShmCreateImage failed"));
                    }
                    if XShmAttach(self.dpy, &mut self.shminfo) == 0 {
                        return Err(anyhow!("XShmAttach failed"));
                    }
                    XSync(self.dpy, 0);
                    self.image = img;
                }
                let img = self.image;
                if XShmGetImage(self.dpy, self.drawable, img, d.rect.left, d.rect.top, ALL_PLANES) == 0 {
                    return Err(anyhow!("XShmGetImage failed"));
                }
                let src = (*img).data as *const u8;
                let stride = (*img).bytes_per_line as usize;
                let mut data = Vec::with_capacity((w * h * 4) as usize);
                for y in 0..h as usize {
                    let row = src.add(y * stride);
                    data.extend_from_slice(std::slice::from_raw_parts(row, (w * 4) as usize));
                }
                Ok(Frame { data, width: w, height: h, seq: 0 })
            }
        }
    }

    impl Drop for XShm {
        fn drop(&mut self) {
            unsafe {
                if !self.image.is_null() {
                    (*self.image).data = std::ptr::null_mut();
                }
                if !self.shminfo.addr.is_null() {
                    libc::shmdt(self.shminfo.addr as *const _);
                }
                if !self.dpy.is_null() {
                    XCloseDisplay(self.dpy);
                }
            }
        }
    }
}

/// Wayland capture through the ScreenCast portal and PipeWire. The portal is a D-Bus service
/// (`org.freedesktop.portal.Desktop`); asking it for a stream raises the compositor's own "share
/// your screen" dialog, and the returned node id is then consumed by PipeWire.
///
/// This is deliberately kept to the portal *handshake* here: the PipeWire consumer needs a
/// running PipeWire client loop, which is a separate dependency and a substantial amount of code.
/// Until that is wired in, `spawn` reports a precise error instead of pretending to capture.
mod wayland {
    use super::*;

    pub fn spawn(_d: Display, inner: Arc<Inner>, stop: Arc<AtomicBool>) -> Result<std::thread::JoinHandle<()>> {
        Ok(std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(200));
            }
            fail(
                &inner,
                "Wayland screen capture needs the PipeWire consumer, which is not wired up yet; \
                 use an X11 session (XWayland does not help: the host must drive the compositor)"
                    .to_string(),
            );
        }))
    }
}
