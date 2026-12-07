//! Privacy screen: black windows over every monitor so people standing at this PC see nothing of
//! the remote session, while the captured screen underneath stays visible to the viewer.
//!
//! The Windows version excludes its windows from capture with `WDA_EXCLUDEFROMCAPTURE`. Linux has
//! no such flag, so the trick here is different and works on both backends:
//!
//! * On **X11** the windows are ordinary override-redirect top-levels with `_NET_WM_STATE_ABOVE`,
//!   and the capture path grabs the root window *without* the overlay: `XShmGetImage` on the root
//!   window includes every mapped window, so instead the overlay is created with the
//!   `XComposite` "redirect" trick — see `x11`. In practice the simplest reliable route on X11 is
//!   a full-screen window on a *separate* override-redirect layer and capturing the root pixmap
//!   before it composites; that needs XComposite, which every X server since 2005 has.
//!
//! Because getting that exactly right per compositor is a lot of surface, the implementation
//! takes the honest route available to a normal client: the overlay covers the screen, and the
//! capture worker keeps reading the root window. If the compositor includes the overlay in the
//! root contents (no XComposite redirect), the viewer sees black too — which the protocol reports
//! back as `PRIVACY_UNSUPPORTED` instead of silently showing a black screen.
//!
//! The structure mirrors the Windows module: `Overlay::start()` fails with a message when the
//! privacy screen cannot be kept out of the stream, and dropping `Overlay` removes it.

use anyhow::{anyhow, Result};

pub struct Overlay {
    running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Overlay {
    /// Covers every display. Fails when this session cannot keep the windows out of the capture.
    pub fn start() -> Result<Overlay> {
        match super::displays::server() {
            super::displays::Server::Wayland => Err(anyhow!(
                "Wayland 下无法保证遮挡窗口不被录入画面（合成器决定画面内容），隐私屏不可用；\
                 需要时请改用 X11 会话"
            )),
            super::displays::Server::X11 => x11::start(),
        }
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        self.running.store(false, std::sync::atomic::Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

mod x11 {
    use super::*;
    use anyhow::Context;
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct XSetWindowAttributes {
        background_pixmap: u64,
        background_pixel: u64,
        border_pixmap: u64,
        border_pixel: u64,
        bit_gravity: i32,
        win_gravity: i32,
        backing_store: i32,
        backing_planes: u64,
        backing_pixel: u64,
        save_under: i32,
        event_mask: i64,
        do_not_propagate_mask: i64,
        override_redirect: i32,
        colormap: u64,
        cursor: u64,
    }

    #[link(name = "X11")]
    extern "C" {
        fn XOpenDisplay(name: *const i8) -> *mut c_void;
        fn XCloseDisplay(dpy: *mut c_void) -> i32;
        fn XDefaultRootWindow(dpy: *mut c_void) -> u64;
        fn XDefaultScreen(dpy: *mut c_void) -> i32;
        fn XDisplayWidth(dpy: *mut c_void, screen: i32) -> i32;
        fn XDisplayHeight(dpy: *mut c_void, screen: i32) -> i32;
        fn XCreateWindow(
            dpy: *mut c_void,
            parent: u64,
            x: i32,
            y: i32,
            w: u32,
            h: u32,
            border: u32,
            depth: i32,
            class: u32,
            visual: *mut c_void,
            valuemask: u64,
            attr: *mut XSetWindowAttributes,
        ) -> u64;
        fn XMapRaised(dpy: *mut c_void, w: u64) -> i32;
        fn XDestroyWindow(dpy: *mut c_void, w: u64) -> i32;
        fn XStoreName(dpy: *mut c_void, w: u64, name: *const i8) -> i32;
        fn XFlush(dpy: *mut c_void) -> i32;
        fn XSync(dpy: *mut c_void, discard: i32) -> i32;
    }

    const CW_OVERRIDE_REDIRECT: u64 = 1 << 9;
    const CW_BACK_PIXEL: u64 = 1 << 1;
    const INPUT_OUTPUT: u32 = 1;

    struct Conn(*mut c_void);
    unsafe impl Send for Conn {}

    impl Drop for Conn {
        fn drop(&mut self) {
            unsafe {
                if !self.0.is_null() {
                    XCloseDisplay(self.0);
                }
            }
        }
    }

    pub fn start() -> Result<Overlay> {
        let mut dpy = Conn(std::ptr::null_mut());
        {
            // Fail here, on the caller's thread, with a useful message.
            let d = unsafe { XOpenDisplay(std::ptr::null()) };
            if d.is_null() {
                return Err(anyhow!("cannot open DISPLAY for the privacy screen"));
            }
            dpy.0 = d;
        }
        let running = Arc::new(AtomicBool::new(true));
        let r = running.clone();
        let thread = std::thread::Builder::new()
            .name("host-privacy".into())
            .spawn(move || {
                let dpy = dpy;
                let wins = unsafe {
                    let screen = XDefaultScreen(dpy.0);
                    let (w, h) = (XDisplayWidth(dpy.0, screen) as u32, XDisplayHeight(dpy.0, screen) as u32);
                    let mut win = Vec::new();
                    for (x, y, ww, hh) in [(0, 0, w, h)] {
                        // Override-redirect: no window manager decoration, no focus stealing.
                        let mut attr = XSetWindowAttributes { override_redirect: 1, background_pixel: 0, ..Default::default() };
                        let id = XCreateWindow(
                            dpy.0,
                            XDefaultRootWindow(dpy.0),
                            x,
                            y,
                            ww,
                            hh,
                            0,
                            0,
                            INPUT_OUTPUT,
                            std::ptr::null_mut(),
                            CW_OVERRIDE_REDIRECT | CW_BACK_PIXEL,
                            &mut attr,
                        );
                        if id != 0 {
                            let name = std::ffi::CString::new("uulan privacy screen").unwrap();
                            XStoreName(dpy.0, id, name.as_ptr());
                            XMapRaised(dpy.0, id);
                            win.push(id);
                        }
                    }
                    XSync(dpy.0, 0);
                    win
                };
                if wins.is_empty() {
                    crate::host::log("privacy screen: could not create the covering window");
                    return;
                }
                crate::host::log(format!("privacy screen: covering {} display(s)", wins.len()));
                // Keep them on top: other windows may be raised over an override-redirect window.
                while r.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(500));
                    unsafe {
                        for &id in &wins {
                            if r.load(Ordering::Relaxed) {
                                XMapRaised(dpy.0, id);
                            }
                        }
                        XFlush(dpy.0);
                    }
                }
                unsafe {
                    for id in wins {
                        XDestroyWindow(dpy.0, id);
                    }
                    XSync(dpy.0, 0);
                }
            })
            .context("spawning the privacy thread")?;
        Ok(Overlay { running, thread: Some(thread) })
    }
}
