//! One viewer session on the Windows host: Hello/HelloAck, the capture -> encode pipeline,
//! input, cursor, audio and clipboard. Mirrors Session in host/Sources/UulanMac/Control.swift.

use super::adapt::{self, RateControl};
use super::capture::Capture;
use super::clipboard::{self, Clipboard, Copied};
use super::displays::{self, Display};
use super::encoder::{EncStats, Encoded, Encoder, Output};
use super::input::Injector;
use super::udp::{Handlers, Udp};
use super::{log, Server};
use crate::files::{Dir, EventFn, FileEvent, FileLink, Purpose, Shelf};
use crate::net::{now_us, read_msg, write_msg};
use crate::proto::*;
use anyhow::{anyhow, Result};
use std::net::{IpAddr, Ipv4Addr, Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const HIDDEN_FPS: u32 = 10;

/// One capture -> encode pipeline at a time. Switching displays replaces the session, and the
/// new one's video thread waits here until the old one has closed its encoder and released
/// Desktop Duplication: NVENC crashed when one encoder was torn down while the next was being
/// created, and two duplications of the same monitor can fail.
static PIPELINE_BUSY: Mutex<bool> = Mutex::new(false);
static PIPELINE_FREE: Condvar = Condvar::new();

struct PipelineGate;

impl PipelineGate {
    /// Waits for the previous pipeline (at most `d`; a wedged one must not block every new
    /// session). Returns the gate and how long it waited.
    fn acquire(d: Duration) -> (PipelineGate, Duration) {
        let t0 = Instant::now();
        let busy = PIPELINE_BUSY.lock().unwrap();
        let (mut busy, timeout) = PIPELINE_FREE.wait_timeout_while(busy, d, |b| *b).unwrap();
        if timeout.timed_out() {
            log("previous video pipeline still closing after 3 s; starting anyway");
        }
        *busy = true;
        (PipelineGate, t0.elapsed())
    }
}

impl Drop for PipelineGate {
    fn drop(&mut self) {
        *PIPELINE_BUSY.lock().unwrap() = false;
        PIPELINE_FREE.notify_all();
    }
}

/// State shared by the session's threads.
pub struct Ctl {
    pub stop: AtomicBool,
    tcp: Mutex<TcpStream>,
    keyframe: AtomicBool,
    last_keyframe_us: AtomicU64,
    pub hidden: AtomicBool,
    pub fps: AtomicU32,
    /// Current bitrate target (the rate control's when the viewer sends telemetry).
    pub kbps: AtomicU32,
    /// The viewer's requested bitrate: the rate control's ceiling.
    ceiling_kbps: u32,
    adaptive: bool,
    viewport: Mutex<Option<(u32, u32)>>,
    viewport_changed: AtomicBool,
    pub cursor_scale: AtomicU32,
    enc_stats: Arc<EncStats>,
    cap_frames: AtomicU64,
    fail: Mutex<Option<String>>,
}

impl Ctl {
    pub fn send(&self, ty: u8, payload: &[u8]) -> bool {
        let mut s = self.tcp.lock().unwrap();
        write_msg(&mut s, ty, payload).is_ok()
    }

    /// A keyframe for the viewer; at most one forced keyframe per 400 ms (they are large).
    pub fn request_keyframe(&self) {
        let now = now_us();
        let last = self.last_keyframe_us.load(Relaxed);
        if last != 0 && now.saturating_sub(last) < 400_000 {
            return;
        }
        self.last_keyframe_us.store(now, Relaxed);
        self.keyframe.store(true, Relaxed);
    }

    /// Ends the session from a worker thread: the control thread sees the socket close.
    fn fail(&self, why: String) {
        *self.fail.lock().unwrap() = Some(why);
        let _ = self.tcp.lock().unwrap().shutdown(Shutdown::Both);
    }
}

pub struct Session {
    pub ctl: Arc<Ctl>,
    token: u32,
    /// The viewer's address: a file connection must come from it too.
    ip: Ipv4Addr,
    files: Mutex<Option<FileLink>>,
    files_cv: Condvar,
    /// Files copied here, for the viewer to paste.
    shelf: Arc<Shelf>,
    file_clip_bidir: bool,
    udp: Arc<Udp>,
    input: Mutex<Option<Arc<Injector>>>,
    clipboard: Mutex<Option<Arc<Clipboard>>>,
    privacy: Mutex<Option<super::privacy::Overlay>>,
    started: AtomicBool,
    stopped: AtomicBool,
}

impl Session {
    fn wait_file_link(&self, timeout: Duration) -> Option<FileLink> {
        let deadline = Instant::now() + timeout;
        let mut g = self.files.lock().unwrap();
        loop {
            if self.stopped.load(Relaxed) {
                return None;
            }
            if let Some(l) = g.as_ref().filter(|l| !l.is_closed()) {
                return Some(l.clone());
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return None;
            }
            let (ng, res) = self.files_cv.wait_timeout(g, rem).unwrap();
            g = ng;
            if res.timed_out() {
                return g.as_ref().filter(|l| !l.is_closed()).cloned();
            }
        }
    }

    pub fn stop(&self, reason: &str, bye: u8) {
        if self.stopped.swap(true, Relaxed) {
            return;
        }
        self.ctl.stop.store(true, Relaxed);
        self.files_cv.notify_all();
        self.shelf.clear();
        self.udp.end_session(self.token);
        if let Some(i) = self.input.lock().unwrap().take() {
            i.release_all();
        }
        if self.privacy.lock().unwrap().take().is_some() {
            log("privacy screen off (session ended)");
        }
        if let Some(f) = self.files.lock().unwrap().take() {
            f.close();
        }
        if let Some(c) = self.clipboard.lock().unwrap().take() {
            c.stop();
        }
        let started = self.started.load(Relaxed);
        if bye != 0 && started {
            self.ctl.send(T_BYE, &[bye]);
        }
        let _ = self.ctl.tcp.lock().unwrap().shutdown(Shutdown::Both);
        if started {
            log(format!("session ended ({reason})"));
        }
    }
}

fn ack_error(tcp: &mut TcpStream, status: u8) {
    let _ = write_msg(tcp, T_HELLO_ACK, &[status]);
}

pub(super) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

/// Stream size for a requested size: fits the display's aspect ratio, never upscales; 0x0 = native.
fn fit(native: (u32, u32), req: (u32, u32)) -> (u32, u32) {
    let (pw, ph) = (native.0.max(2) as f64, native.1.max(2) as f64);
    let (w, h) = if req.0 > 0 && req.1 > 0 {
        let s = (req.0 as f64 / pw).min(req.1 as f64 / ph).min(1.0);
        ((pw * s) as u32, (ph * s) as u32)
    } else {
        (native.0, native.1)
    };
    (w.max(2) & !1, h.max(2) & !1)
}

/// Shrinks the stream to the viewer's window (same math as the Mac host, so it lands 1:1).
fn window_size(native: (u32, u32), base: (u32, u32), viewport: Option<(u32, u32)>) -> (u32, u32) {
    let (pw, ph) = (native.0.max(2) as f64, native.1.max(2) as f64);
    let mut s = base.0 as f64 / pw;
    if let Some((vw, vh)) = viewport.filter(|v| v.0 > 0 && v.1 > 0) {
        s = s.min(vw as f64 / pw).min(vh as f64 / ph);
    }
    s = s.max(640.0 / pw);
    let w = ((pw * s).floor() as u32) & !1;
    let h = ((w as f64 * ph / pw).floor() as u32) & !1;
    (w.min(base.0), h.min(base.1))
}

/// The controller's bitrate is for the full session size; a smaller stream needs less
/// (sqrt: smaller pictures get more bits per pixel, so text stays crisp).
fn effective_kbps(kbps: u32, base: (u32, u32), cur: (u32, u32)) -> u32 {
    let ratio = (cur.0 as f64 * cur.1 as f64) / (base.0 as f64 * base.1 as f64).max(1.0);
    ((kbps as f64 * ratio.sqrt().clamp(0.5, 1.0)) as u32).max(2_000)
}

pub fn run(server: Arc<Server>, stream: TcpStream) {
    let peer = match stream.peer_addr() {
        Ok(a) => a,
        Err(_) => return,
    };
    let IpAddr::V4(ip) = peer.ip() else { return };
    let _ = stream.set_nodelay(true);
    log(format!("TCP connection from {peer}"));
    let mut rd = match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    let _ = rd.set_read_timeout(Some(Duration::from_secs(10)));
    let Ok((ty, body)) = read_msg(&mut rd) else { return };
    let _ = rd.set_read_timeout(None);
    if ty == FILE_HELLO {
        return files_connect(&server, stream, ip, &body);
    }
    if ty != T_HELLO {
        return;
    }
    let mut r = Reader::new(&body);
    let Some(version) = r.u16() else { return };
    if version != VERSION {
        log(format!("client protocol v{version}, host v{VERSION}: rejected"));
        return ack_error(&mut rd, 2);
    }
    let (Some(req_w), Some(req_h), Some(req_fps), Some(req_kbps), Some(codec), Some(flags), Some(display_id), Some(pw_len)) =
        (r.u16(), r.u16(), r.u16(), r.u32(), r.u8(), r.u8(), r.u32(), r.u16())
    else {
        return;
    };
    let Some(pw) = r.bytes(pw_len as usize) else { return };
    // Optional trailer (newer viewers, on an in-place reconnect): the window's video area, so the
    // stream starts at the window's size instead of being re-created at it right after.
    let hello_viewport = match (r.u16(), r.u16()) {
        (Some(w), Some(h)) if w > 0 && h > 0 => Some((w as u32, h as u32)),
        _ => None,
    };
    if !server.password_matches(pw) {
        log(format!("wrong password from {ip}"));
        return ack_error(&mut rd, 1);
    }

    let fps = (req_fps as u32).clamp(10, server.opts.max_fps);
    let kbps = req_kbps.clamp(2_000, server.opts.max_kbps);
    // The cursor is always drawn by the viewer (Desktop Duplication frames have none).
    let mut granted = flags & (F_AUDIO | F_CLIPBOARD | F_TELEMETRY);
    if granted & F_CLIPBOARD != 0 {
        granted |= flags & F_FILE_CLIP;
        if granted & F_FILE_CLIP != 0 {
            granted |= flags & F_FILE_CLIP_BIDIR;
        }
    }
    granted |= flags & F_FILE_BROWSE;
    let want_444 = (flags & F_CHROMA_444 != 0) && codec == 1;
    let file_clip_bidir = granted & F_FILE_CLIP_BIDIR != 0;
    let telemetry = granted & F_TELEMETRY != 0;
    let all = displays::all();
    let Some(display) = displays::choose(&all, display_id) else {
        log("no display to capture");
        return ack_error(&mut rd, 3);
    };

    let token = {
        use std::hash::{BuildHasher, Hasher};
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(now_us());
        (h.finish() as u32).max(1)
    };
    let ctl = Arc::new(Ctl {
        stop: AtomicBool::new(false),
        tcp: Mutex::new(stream),
        keyframe: AtomicBool::new(false),
        last_keyframe_us: AtomicU64::new(0),
        hidden: AtomicBool::new(false),
        fps: AtomicU32::new(fps),
        // With telemetry, start moderate and ramp up while the link stays clean (a 4K keyframe
        // at 400 Mbit/s floods a Wi-Fi link before the first report could cut it).
        kbps: AtomicU32::new(if telemetry { kbps.min(adapt::START_KBPS) } else { kbps }),
        ceiling_kbps: kbps,
        adaptive: telemetry,
        viewport: Mutex::new(hello_viewport),
        viewport_changed: AtomicBool::new(false),
        cursor_scale: AtomicU32::new(1f32.to_bits()),
        enc_stats: Arc::new(EncStats::default()),
        cap_frames: AtomicU64::new(0),
        fail: Mutex::new(None),
    });
    let session = Arc::new(Session {
        ctl: ctl.clone(),
        token,
        ip,
        files: Mutex::new(None),
        files_cv: Condvar::new(),
        shelf: Arc::new(Shelf::default()),
        file_clip_bidir,
        udp: server.udp.clone(),
        input: Mutex::new(None),
        clipboard: Mutex::new(None),
        privacy: Mutex::new(None),
        started: AtomicBool::new(false),
        stopped: AtomicBool::new(false),
    });
    server.activate(&session);

    let inj = Arc::new(Injector::new(
        display.rect,
        Box::new({
            let ctl = ctl.clone();
            move |app: Option<&str>| {
                let mut b = vec![app.is_some() as u8];
                b.extend_from_slice(app.unwrap_or("").as_bytes());
                ctl.send(T_INPUT_BLOCKED, &b);
            }
        }),
    ));
    *session.input.lock().unwrap() = Some(inj.clone());
    {
        let (i1, i2, c) = (inj.clone(), inj.clone(), ctl.clone());
        server.udp.begin_session(
            token,
            ip,
            telemetry,
            Handlers {
                mouse_move: Box::new(move |x, y| i1.mouse_move(x, y)),
                mouse_rel: Box::new(move |dx, dy| i2.mouse_rel(dx, dy)),
                ready: Box::new(move || c.request_keyframe()),
            },
        );
    }

    let (tx, rx) = sync_channel(1);
    {
        let (ctl, udp, display) = (ctl.clone(), server.udp.clone(), display.clone());
        let req = (req_w as u32, req_h as u32);
        let _ = std::thread::Builder::new()
            .name("host-video".into())
            .spawn(move || video_main(ctl, udp, display, req, codec == 1, want_444, token, tx));
    }
    let init = rx.recv().unwrap_or_else(|_| Err(anyhow!("video thread died")));
    let init = match init {
        Ok(i) => i,
        Err(e) => {
            log(format!("failed to start: {e:#}"));
            // 4: the viewer says how to fix it (install the system service).
            #[cfg(windows)]
            let secure = e.is::<super::capture::SecureDesktop>();
            // Linux has no secure desktop: capture either works or it does not.
            #[cfg(not(windows))]
            let secure = false;
            ack_error(&mut rd, if secure { 4 } else { 3 });
            session.stop("start failed", 0);
            server.finished(&session);
            return;
        }
    };
    if init.chroma_444 {
        granted |= F_CHROMA_444;
    }

    let mut w = Writer::with_capacity(256);
    w.u8(0)
        .u32(token)
        .u16(server.udp.port)
        .u16(init.size.0 as u16)
        .u16(init.size.1 as u16)
        .u16(fps as u16)
        .u32(kbps)
        .u8(init.hevc as u8)
        .u8(granted)
        .u32(display.id);
    write_displays(&mut w, &displays::infos(&all));
    w.str8(&server.name).u8(OS_WINDOWS);
    ctl.send(T_HELLO_ACK, &w.0);
    if telemetry {
        let mut t = Writer::with_capacity(12);
        t.u8(STREAM_TARGETS_SCHEMA).u8(0).u16(fps as u16).u32(ctl.kbps.load(Relaxed)).u32(1);
        ctl.send(T_STREAM_TARGETS, &t.0);
    }
    session.started.store(true, Relaxed);
    log(format!(
        "session started for {ip}: {} {}x{}@{fps} {kbps} kbps {} c444={} via {} on {} audio={} clipboard={} file_clip={} bidir={}",
        display.name,
        init.size.0,
        init.size.1,
        if init.hevc { "HEVC" } else { "H.264" },
        init.chroma_444,
        init.encoder,
        init.adapter,
        granted & F_AUDIO != 0,
        granted & F_CLIPBOARD != 0,
        granted & F_FILE_CLIP != 0,
        file_clip_bidir
    ));
    server.status(Some(format!("{ip} · {}×{} · {}", init.size.0, init.size.1, display.name)));

    {
        let c = ctl.clone();
        let _ = std::thread::Builder::new().name("host-cursor".into()).spawn(move || {
            super::cursor::run(&c.stop, &c.cursor_scale, |t, p| {
                c.send(t, &p);
            })
        });
    }
    if granted & F_AUDIO != 0 {
        let (c, udp) = (ctl.clone(), server.udp.clone());
        let _ = std::thread::Builder::new().name("host-audio".into()).spawn(move || {
            super::audio::run(&c.stop, |pcm, us| udp.send_audio(pcm, 2, 48_000, us, token))
        });
    }
    if granted & F_CLIPBOARD != 0 {
        let (c, shelf) = (ctl.clone(), session.shelf.clone());
        let cb = clipboard::start(granted & F_FILE_CLIP != 0, move |copied| match copied {
            Copied::Text(text) => {
                let mut w = Writer::with_capacity(text.len() + 1);
                w.u8(CLIP_TEXT).bytes(text.as_bytes());
                c.send(T_CLIPBOARD, &w.0);
            }
            Copied::Files(paths) => {
                let clip = shelf.offer(paths);
                log(format!("copied here: {} ({:?} files, {:?} bytes), clip {}", clip.label(), clip.files, clip.total, clip.id));
                c.send(T_CLIPBOARD, &clip.encode());
            }
            Copied::ClearFiles => {
                c.send(T_CLIPBOARD, &crate::files::ClipFiles::empty().encode());
            }
        });
        *session.clipboard.lock().unwrap() = Some(cb);
    }

    while let Ok((ty, body)) = read_msg(&mut rd) {
        dispatch(&session, &inj, ty, &body);
    }
    let reason = ctl.fail.lock().unwrap().take().unwrap_or_else(|| "connection closed".into());
    session.stop(&reason, 0);
    server.finished(&session);
}

/// The viewer's file connection (FILE_HELLO with the current session's token, from its address).
fn files_connect(server: &Server, stream: TcpStream, ip: Ipv4Addr, body: &[u8]) {
    let token = FileLink::hello_token(body);
    let cur = server.current.lock().unwrap().clone();
    let Some(s) = cur.filter(|s| Some(s.token) == token && s.ip == ip && s.started.load(Relaxed) && !s.stopped.load(Relaxed))
    else {
        log(format!("file connection from {ip} refused: no such session"));
        return FileLink::reject(stream);
    };
    let weak = Arc::downgrade(&s);
    let ev: EventFn = Arc::new(move |e: FileEvent| {
        if let Some(line) = e.log_line() {
            log(line);
        }
        match e {
            FileEvent::Done { dir: Dir::Recv, purpose: Purpose::Save, items, .. } => {
                if let Some(p) = items.first() {
                    super::reveal(p);
                }
            }
            // Files the viewer pasted: onto the clipboard, then Ctrl+V where the focus is.
            FileEvent::Paste(items) => {
                let Some(s) = weak.upgrade() else { return };
                let (cb, inj) = (s.clipboard.lock().unwrap().clone(), s.input.lock().unwrap().clone());
                match (cb, inj) {
                    (Some(cb), Some(inj)) => cb.paste_files(items, Box::new(move || inj.paste())),
                    _ => log("paste: clipboard sync is off"),
                }
            }
            _ => {}
        }
    });
    let dest: crate::files::DestFn = Arc::new(|p| match p {
        Purpose::Save => super::user_downloads(),
        _ => super::user_stage(),
    });
    match FileLink::accept(stream, dest, ev) {
        Ok(link) => {
            log(format!("file connection from {ip}"));
            link.set_shelf(s.shelf.clone());
            link.set_browse(super::browse());
            if let Some(old) = s.files.lock().unwrap().replace(link) {
                old.close();
            }
            s.files_cv.notify_all();
            if s.stopped.load(Relaxed) {
                if let Some(l) = s.files.lock().unwrap().take() {
                    l.close();
                }
            }
        }
        Err(e) => log(format!("file connection from {ip}: {e:#}")),
    }
}

fn dispatch(s: &Arc<Session>, inj: &Injector, ty: u8, body: &[u8]) {
    let mut r = Reader::new(body);
    match ty {
        T_KEY => {
            if let (Some(sc), Some(f)) = (r.u16(), r.u8()) {
                inj.key(sc, f & 1 != 0);
            }
        }
        T_MOUSE_BUTTON => {
            if let (Some(b), Some(f), Some(x), Some(y)) = (r.u8(), r.u8(), r.u16(), r.u16()) {
                inj.button(b, f & 1 != 0, x, y, f & 2 != 0);
            }
        }
        T_SCROLL => {
            if let (Some(dx), Some(dy)) = (r.u16(), r.u16()) {
                inj.scroll(dx as i16, dy as i16);
            }
        }
        T_REQUEST_KEYFRAME => s.ctl.request_keyframe(),
        T_VIEWPORT => {
            if let (Some(w), Some(h)) = (r.u16(), r.u16()) {
                *s.ctl.viewport.lock().unwrap() = Some((w as u32, h as u32));
                s.ctl.viewport_changed.store(true, Relaxed);
            }
        }
        T_VISIBILITY => {
            if let Some(v) = r.u8() {
                s.ctl.hidden.store(v == 0, Relaxed);
            }
        }
        T_RELEASE_ALL => inj.release_all(),
        T_FILE_PULL => {
            let link = s.files.lock().unwrap().clone().filter(|l| !l.is_closed());
            let Some(link) = link else {
                return log("file pull without a file connection");
            };
            let paths = super::clipboard_files();
            if paths.is_empty() {
                link.notice("对方电脑的剪贴板里没有文件：先在那台电脑上选中文件，按 Ctrl+C 复制");
            } else {
                log(format!("sending {} copied item(s) to the viewer", paths.len()));
                link.send(paths);
            }
        }
        T_PRIVACY => {
            let on = r.u8() == Some(1);
            let state = {
                let mut p = s.privacy.lock().unwrap();
                if !on {
                    if p.take().is_some() {
                        log("privacy screen off");
                    }
                    PRIVACY_OFF
                } else if p.is_some() || s.stopped.load(Relaxed) {
                    if p.is_some() { PRIVACY_ON } else { PRIVACY_OFF }
                } else {
                    match super::privacy::Overlay::start() {
                        Ok(o) => {
                            *p = Some(o);
                            log("privacy screen on");
                            PRIVACY_ON
                        }
                        Err(e) => {
                            log(format!("privacy screen unavailable: {e:#}"));
                            PRIVACY_UNSUPPORTED
                        }
                    }
                }
            };
            s.ctl.send(T_PRIVACY, &[state]);
        }
        T_CLIPBOARD => match r.u8() {
            Some(CLIP_TEXT) => {
                if let (Ok(text), Some(cb)) = (String::from_utf8(r.rest().to_vec()), s.clipboard.lock().unwrap().clone()) {
                    cb.apply(text);
                }
            }
            Some(CLIP_FILES) if s.file_clip_bidir => {
                if let (Some(clip), Some(cb)) = (crate::files::ClipFiles::decode(r.rest()), s.clipboard.lock().unwrap().clone()) {
                    if clip.tops.is_empty() {
                        cb.withdraw_files();
                    } else {
                        let weak = Arc::downgrade(s);
                        #[cfg(windows)]
                        let link = crate::win::clipfiles::ClipLink::Dynamic(Arc::new(move |timeout| {
                            weak.upgrade().and_then(|s| s.wait_file_link(timeout))
                        }));
                        // Linux has no virtual-file clipboard: the paths exist on this PC and the
                        // viewer reads them over the file channel, so the link is a no-op token.
                        #[cfg(not(windows))]
                        let link = {
                            let _ = &weak;
                            super::clipboard::ClipLink
                        };
                        cb.offer_files(clip, link);
                    }
                }
            }
            _ => {}
        },
        _ => {}
    }
}

/// Whether this capture path can produce 4:4:4 at `size`. On Windows that is a question for the
/// GPU video processor; on Linux the answer is already known (the encoder is 4:2:0 only), and the
/// capability probe takes a Direct3D format constant that does not exist there.
#[cfg(windows)]
fn allow_444(cap: &Capture, size: (u32, u32)) -> bool {
    cap.can_output(windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_AYUV, size)
}

#[cfg(not(windows))]
fn allow_444(_cap: &Capture, _size: (u32, u32)) -> bool {
    false
}

struct VideoInit {
    size: (u32, u32),
    hevc: bool,
    chroma_444: bool,
    encoder: String,
    adapter: String,
}

#[cfg(windows)]
fn raise_priority() {
    unsafe {
        use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST};
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
}

/// The capture→encode→send path is the one that must not be preempted. Windows sets
/// THREAD_PRIORITY_HIGHEST; Linux drops to a small negative nice value (SCHED_OTHER, still a
/// normal process, no root needed for -5) which has the same effect against other desktop work.
#[cfg(not(windows))]
fn raise_priority() {
    #[cfg(target_os = "linux")]
    unsafe {
        // `setpriority(PRIO_PROCESS, 0, -5)`: 0 = the calling thread's process; failures are
        // expected without CAP_SYS_NICE and are not worth a log line.
        extern "C" {
            fn setpriority(which: i32, who: u32, prio: i32) -> i32;
        }
        const PRIO_PROCESS: i32 = 0;
        let _ = setpriority(PRIO_PROCESS, 0, -5);
    }
}

#[allow(clippy::too_many_arguments)]
fn video_main(
    ctl: Arc<Ctl>,
    udp: Arc<Udp>,
    display: Display,
    req: (u32, u32),
    hevc: bool,
    want_444: bool,
    token: u32,
    init_tx: SyncSender<Result<VideoInit>>,
) {
    // Declared first, so it is released last: after the encoder and the capture below.
    let (_gate, waited) = PipelineGate::acquire(Duration::from_secs(3));
    #[cfg(windows)]
    let _com = crate::win::ComGuard::init();
    #[cfg(windows)]
    let _mf = match crate::win::MfGuard::startup() {
        Ok(m) => m,
        Err(e) => {
            let _ = init_tx.send(Err(e));
            return;
        }
    };
    if ctl.stop.load(Relaxed) {
        let _ = init_tx.send(Err(anyhow!("session replaced while waiting")));
        return;
    }
    raise_priority();
    let next_id = Arc::new(AtomicU32::new(1));
    let out: Output = {
        let udp = udp.clone();
        Arc::new(move |e: Encoded| udp.send_frame(e.data, e.key, e.capture_us, e.id, token))
    };
    let setup = || -> Result<(Capture, Encoder, (u32, u32), (u32, u32), [u128; 2])> {
        let t0 = Instant::now();
        let cap = Capture::new(&display)?;
        let t1 = Instant::now();
        let base = fit(cap.native, req);
        // The viewer's window if it told us in Hello, else the full session size.
        let vp = *ctl.viewport.lock().unwrap();
        let size = if vp.is_some() { window_size(cap.native, base, vp) } else { base };
        let (fps, kbps) = (ctl.fps.load(Relaxed), ctl.kbps.load(Relaxed));
        let mut want_444 = hevc && want_444;
        if want_444 && !allow_444(&cap, size) {
            log("4:4:4: the GPU can't convert the desktop to AYUV, streaming 4:2:0");
            want_444 = false;
        }
        let enc = Encoder::new(
            &cap.device,
            cap.vendor,
            size.0,
            size.1,
            fps,
            effective_kbps(kbps, base, size),
            hevc,
            want_444,
            next_id.clone(),
            out.clone(),
            ctl.enc_stats.clone(),
        )?;
        Ok((cap, enc, base, size, [(t1 - t0).as_millis(), t1.elapsed().as_millis()]))
    };
    let (mut cap, enc, base, size, ms) = match setup() {
        Ok(x) => x,
        Err(e) => {
            let _ = init_tx.send(Err(e));
            return;
        }
    };
    log(format!(
        "pipeline ready: waited {} ms for the previous one, capture {} ms ({}), encoder {} ms",
        waited.as_millis(),
        ms[0],
        cap.setup,
        ms[1]
    ));
    let _ = init_tx.send(Ok(VideoInit {
        size,
        hevc: enc.hevc,
        chroma_444: enc.chroma_444,
        encoder: enc.name.clone(),
        adapter: cap.adapter.clone(),
    }));
    ctl.cursor_scale.store((size.0 as f32 / cap.native.0.max(1) as f32).to_bits(), Relaxed);
    let mut enc = Some(enc);
    if let Err(e) = video_loop(&ctl, &udp, &mut cap, &mut enc, base, size, &next_id, &out, token) {
        log(format!("video pipeline stopped: {e:#}"));
        ctl.fail(format!("video pipeline: {e}"));
    }
    let t = Instant::now();
    drop(enc);
    drop(cap);
    if t.elapsed() > Duration::from_millis(100) {
        log(format!("video pipeline closed in {} ms", t.elapsed().as_millis()));
    }
}

#[allow(clippy::too_many_arguments)]
fn video_loop(
    ctl: &Ctl,
    udp: &Udp,
    cap: &mut Capture,
    enc_slot: &mut Option<Encoder>,
    base: (u32, u32),
    start: (u32, u32),
    next_id: &Arc<AtomicU32>,
    out: &Output,
    token: u32,
) -> Result<()> {
    let mut cur = start;
    let mut rate = ctl.adaptive.then(|| RateControl::new(ctl.ceiling_kbps, ctl.kbps.load(Relaxed), Instant::now()));
    let mut targets_rev = 1u32;
    let mut pending: Option<u64> = None;
    let mut next_due = Instant::now();
    let mut last_resize: Option<Instant> = None;
    let mut was_hidden = false;
    let mut last_log = Instant::now();
    let mut prev = [0u64; 9];
    let mut cold_snapshot_tried = false;
    let mut secure_desktop = false;
    while !ctl.stop.load(Relaxed) {
        let (hevc, chroma_444) = enc_slot.as_ref().map_or((false, false), |e| (e.hevc, e.chroma_444));
        // Window-sized stream: re-create the encoder at the new size, continuing the frame ids.
        if ctl.viewport_changed.load(Relaxed) && last_resize.map_or(true, |t| t.elapsed() >= Duration::from_secs(1)) {
            ctl.viewport_changed.store(false, Relaxed);
            let vp = *ctl.viewport.lock().unwrap();
            let want = window_size(cap.native, base, vp);
            let tiny = want != base && want.0.abs_diff(cur.0) < (cur.0 / 20).max(32);
            if want != cur && !tiny {
                *enc_slot = None; // drained and shut down: no more ids from the old size
                let first = next_id.load(Relaxed);
                let fps = if ctl.hidden.load(Relaxed) { HIDDEN_FPS } else { ctl.fps.load(Relaxed) };
                let kbps = effective_kbps(ctl.kbps.load(Relaxed), base, want);
                let e = Encoder::new(
                    &cap.device,
                    cap.vendor,
                    want.0,
                    want.1,
                    fps,
                    kbps,
                    hevc,
                    chroma_444,
                    next_id.clone(),
                    out.clone(),
                    ctl.enc_stats.clone(),
                )?;
                let mut w = Writer::with_capacity(8);
                w.u16(want.0 as u16).u16(want.1 as u16).u32(first);
                ctl.send(T_STREAM_SIZE, &w.0);
                log(format!("stream {}x{} -> {}x{} (window {:?})", cur.0, cur.1, want.0, want.1, vp));
                cur = want;
                *enc_slot = Some(e);
                was_hidden = false;
                ctl.cursor_scale.store((cur.0 as f32 / cap.native.0.max(1) as f32).to_bits(), Relaxed);
                last_resize = Some(Instant::now());
                if cap.has_image() {
                    pending = Some(now_us());
                }
            }
        }
        let enc = enc_slot.as_ref().unwrap();
        // Minimized viewer: nobody is looking, so a low frame rate.
        let hidden = ctl.hidden.load(Relaxed);
        let fps = if hidden { HIDDEN_FPS } else { ctl.fps.load(Relaxed).max(1) };
        if hidden != was_hidden {
            let kbps = effective_kbps(ctl.kbps.load(Relaxed), base, cur);
            enc.set_rate(fps, if hidden { (kbps * HIDDEN_FPS / ctl.fps.load(Relaxed).max(1)).max(2_000) } else { kbps });
            log(if hidden { "viewer minimized: 10 fps" } else { "viewer restored" });
            was_hidden = hidden;
        }
        if let Some(rc) = rate.as_mut() {
            for rep in udp.take_telemetry(token) {
                let Some((kbps, why)) = rc.on_report(rep, udp.stats.bytes.load(Relaxed), Instant::now()) else { continue };
                let old = ctl.kbps.swap(kbps, Relaxed);
                if !hidden {
                    enc.set_rate(fps, effective_kbps(kbps, base, cur));
                }
                log(format!("bitrate {} -> {} Mbit/s: {why}", old / 1000, kbps / 1000));
                targets_rev += 1;
                let mut t = Writer::with_capacity(12);
                t.u8(STREAM_TARGETS_SCHEMA).u8(3).u16(ctl.fps.load(Relaxed) as u16).u32(kbps).u32(targets_rev);
                ctl.send(T_STREAM_TARGETS, &t.0);
            }
        }
        let interval = Duration::from_secs_f64(1.0 / fps as f64);
        let timeout = match pending {
            Some(_) => next_due.saturating_duration_since(Instant::now()).as_millis() as u32,
            None => 16,
        };
        let got = cap.acquire(timeout)?;
        if cap.secure_desktop != secure_desktop {
            secure_desktop = cap.secure_desktop;
            ctl.send(T_SECURE_DESKTOP, &[secure_desktop as u8]);
            log(if secure_desktop {
                "lock screen / UAC prompt up: the viewer can't see it without the system service"
            } else {
                "back on the desktop"
            });
        }
        if let Some(t) = got {
            pending = Some(t);
            ctl.cap_frames.fetch_add(1, Relaxed);
        } else if !cap.has_image() && !cold_snapshot_tried {
            cold_snapshot_tried = true;
            // GDI reads this thread's desktop: be on the input one (the lock screen, a UAC
            // prompt) so the first picture is what the screen shows.
            super::desktop::follow();
            match cap.snapshot() {
                Ok(Some(t)) => {
                    pending = Some(t);
                    ctl.cap_frames.fetch_add(1, Relaxed);
                    log("capture: cold-start GDI snapshot captured");
                }
                Ok(None) => {}
                Err(e) => log(format!("capture: cold-start GDI snapshot skipped: {e:#}")),
            }
        }
        if ctl.keyframe.swap(false, Relaxed) {
            enc.request_keyframe();
            // A still screen produces no new frames: re-send the last picture as the keyframe.
            if pending.is_none() && cap.has_image() {
                pending = Some(now_us());
            }
        }
        if let Some(t) = pending {
            if Instant::now() >= next_due && enc.wait_ready(Duration::from_millis(2)) {
                let tex = match cap.convert(cur.0, cur.1, enc.chroma_444) {
                    Ok(tex) => tex,
                    // 4:4:4 conversion failed after all: carry on in 4:2:0 (the viewer follows the
                    // SPS of the next keyframe) rather than ending the session.
                    Err(e) if enc.chroma_444 => {
                        log(format!("4:4:4: conversion failed ({e:#}), switching to 4:2:0"));
                        *enc_slot = None;
                        let kbps = effective_kbps(ctl.kbps.load(Relaxed), base, cur);
                        *enc_slot = Some(Encoder::new(
                            &cap.device,
                            cap.vendor,
                            cur.0,
                            cur.1,
                            fps,
                            kbps,
                            hevc,
                            false,
                            next_id.clone(),
                            out.clone(),
                            ctl.enc_stats.clone(),
                        )?);
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                enc.submit(&tex, t)?;
                pending = None;
                let slack = (interval / 8).min(Duration::from_millis(2));
                next_due = Instant::now() + interval - slack;
            }
        }
        if last_log.elapsed() >= Duration::from_secs(5) {
            let dt = last_log.elapsed().as_secs_f64();
            last_log = Instant::now();
            let s = &ctl.enc_stats;
            let u = &udp.stats;
            let now = [
                ctl.cap_frames.load(Relaxed),
                s.frames.load(Relaxed),
                s.encode_us_sum.load(Relaxed),
                s.keyframes.load(Relaxed),
                u.bytes.load(Relaxed),
                u.retransmits.load(Relaxed),
                u.cap_to_tx_sum_us.load(Relaxed),
                u.frames.load(Relaxed),
                u.retx_deduped.load(Relaxed),
            ];
            let d: Vec<u64> = now.iter().zip(prev.iter()).map(|(a, b)| a.wrapping_sub(*b)).collect();
            log(format!(
                "{}x{} capture {:.0} fps | encode {:.0} fps avg {:.1} ms (key {}) | capture→send {:.1} ms | send {:.1} Mbit/s, retx {} (dup {}), target {} Mbit/s",
                cur.0,
                cur.1,
                d[0] as f64 / dt,
                d[1] as f64 / dt,
                d[2] as f64 / d[1].max(1) as f64 / 1000.0,
                d[3],
                d[6] as f64 / d[7].max(1) as f64 / 1000.0,
                d[4] as f64 * 8.0 / dt / 1e6,
                d[5],
                d[8],
                ctl.kbps.load(Relaxed) / 1000,
            ));
            prev = now;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sizes() {
        assert_eq!(fit((2560, 1440), (0, 0)), (2560, 1440));
        assert_eq!(fit((2560, 1440), (1920, 1080)), (1920, 1080));
        assert_eq!(fit((2560, 1600), (1920, 1080)), (1728, 1080));
        assert_eq!(window_size((2560, 1440), (2560, 1440), Some((1280, 800))), (1280, 720));
    }
}
