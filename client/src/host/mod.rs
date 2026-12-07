//! The host: shares this PC's screen with a uulan viewer, speaking protocol v2 (see
//! PROTOCOL.md). One implementation, two backends.
//!
//! What is platform-locked is only the backend: capture, encode, input injection, display
//! enumeration, clipboard, cursor and audio. The session loop (`session.rs`), the rate control
//! (`adapt.rs`) and the paced UDP sender (`udp.rs`) carry no platform code worth speaking of, so
//! both platforms share them verbatim and provide their own versions of the backend modules
//! under the same names.
//!
//! * **Windows**: Desktop Duplication -> D3D11 video processor (NV12) -> hardware MFT encoder,
//!   `SendInput` for keyboard/mouse, WASAPI loopback for sound.
//! * **Linux**: XShm (or the ScreenCast portal) -> CPU BGRA -> ffmpeg, `/dev/uinput` for
//!   keyboard/mouse, PulseAudio/PipeWire monitor for sound. See `linux/mod.rs`.

mod adapt;
#[cfg(windows)]
mod audio;
#[cfg(windows)]
mod capture;
#[cfg(windows)]
mod clipboard;
#[cfg(windows)]
mod cursor;
#[cfg(windows)]
mod desktop;
#[cfg(windows)]
mod displays;
#[cfg(windows)]
mod encoder;
#[cfg(windows)]
mod input;
#[cfg(windows)]
pub(crate) use input::self_elevated;
#[cfg(windows)]
mod nvenc;
#[cfg(windows)]
mod privacy;
#[cfg(windows)]
pub mod service;
#[cfg(target_os = "linux")]
mod linux;
mod session;
mod udp;

#[cfg(target_os = "linux")]
pub use linux::{audio, capture, clipboard, cursor, desktop, displays, encoder, input, privacy};

use crate::proto::*;
use anyhow::{Context, Result};
use session::Session;
use std::io::Write;
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

pub struct HostOptions {
    pub port: u16,
    pub password: String,
    pub max_fps: u32,
    pub max_kbps: u32,
}

impl Default for HostOptions {
    fn default() -> Self {
        HostOptions { port: DEFAULT_PORT, password: String::new(), max_fps: 240, max_kbps: 400_000 }
    }
}

static LOG: Mutex<Option<std::fs::File>> = Mutex::new(None);

/// This process is the system host (service.rs): SYSTEM in the user's session.
static SYSTEM_MODE: AtomicBool = AtomicBool::new(false);

pub(crate) fn system_mode() -> bool {
    SYSTEM_MODE.load(Relaxed)
}

pub fn log(msg: impl AsRef<str>) {
    let line = format!("[{:10.3}] {}", crate::net::now_us() as f64 / 1e6, msg.as_ref());
    eprintln!("{line}");
    if let Ok(mut g) = LOG.lock() {
        if let Some(f) = g.as_mut() {
            let _ = writeln!(f, "{line}");
        }
    }
}

fn open_log() {
    open_log_named("host.log");
}

/// The service and the system host log to %ProgramData%\uulan (SYSTEM's %APPDATA% is buried
/// in System32).
pub(crate) fn open_log_at(path: &std::path::Path) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::rename(path, path.with_extension("old.log"));
    if let Ok(f) = std::fs::File::create(path) {
        *LOG.lock().unwrap() = Some(f);
    }
}

fn open_log_named(name: &str) {
    if let Ok(dir) = std::env::var("APPDATA") {
        let dir = std::path::Path::new(&dir).join("uulan");
        let _ = std::fs::create_dir_all(&dir);
        if let Ok(f) = std::fs::File::create(dir.join(name)) {
            *LOG.lock().unwrap() = Some(f);
        }
    }
}

pub struct Server {
    pub opts: HostOptions,
    password: Mutex<String>,
    pub name: String,
    pub udp: Arc<udp::Udp>,
    /// Off: new connections are refused and discovery stays silent (sockets stay bound, so
    /// switching back on is instant).
    enabled: Arc<AtomicBool>,
    current: Mutex<Option<Arc<Session>>>,
    on_status: Mutex<Option<Box<dyn Fn(Option<String>) + Send>>>,
}

impl Server {
    /// A session whose password checked out becomes the active one; the old viewer gets Bye.
    fn activate(&self, s: &Arc<Session>) {
        let old = self.current.lock().unwrap().replace(s.clone());
        if let Some(old) = old.filter(|o| !Arc::ptr_eq(o, s)) {
            old.stop("replaced by a new connection", BYE_REPLACED);
        }
    }

    fn finished(&self, s: &Arc<Session>) {
        let mut cur = self.current.lock().unwrap();
        if cur.as_ref().is_some_and(|c| Arc::ptr_eq(c, s)) {
            *cur = None;
            drop(cur);
            self.status(None);
        }
    }

    fn status(&self, s: Option<String>) {
        if let Some(f) = self.on_status.lock().unwrap().as_ref() {
            f(s);
        }
    }

    pub fn password_matches(&self, pw: &[u8]) -> bool {
        session::constant_time_eq(pw, self.password.lock().unwrap().as_bytes())
    }

    /// Takes effect for the next connection.
    pub fn set_password(&self, pw: &str) {
        *self.password.lock().unwrap() = pw.to_string();
    }

    pub fn set_on_status(&self, f: Box<dyn Fn(Option<String>) + Send>) {
        *self.on_status.lock().unwrap() = Some(f);
    }

    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Relaxed);
        if !on {
            self.disconnect();
        }
        log(format!("host {}", if on { "enabled" } else { "disabled" }));
    }

    /// Disconnects the current viewer (from the host's UI).
    pub fn disconnect(&self) {
        let cur = self.current.lock().unwrap().clone();
        if let Some(s) = cur {
            s.stop("disconnected on the host", BYE_CLOSED_ON_HOST);
        }
    }
}

/// Where files from the viewer go: the Downloads folder of the user at this PC (the system
/// host: of the signed-in user; at the sign-in screen, the public Downloads).
#[cfg(windows)]
pub(crate) fn user_downloads() -> std::path::PathBuf {
    if !system_mode() {
        return crate::win::shell::downloads(None);
    }
    match service::user_token() {
        Some(t) => crate::win::shell::downloads(Some(t.0)),
        None => std::env::var_os("PUBLIC").map(std::path::PathBuf::from).unwrap_or_else(|| "C:\\Users\\Public".into()).join("Downloads"),
    }
}

/// Where files the viewer pastes are staged: the signed-in user's temp folder (Explorer, running
/// as that user, copies them from there).
#[cfg(windows)]
pub(crate) fn user_stage() -> std::path::PathBuf {
    let temp = if !system_mode() {
        crate::win::shell::user_temp(None)
    } else {
        match service::user_token() {
            Some(t) => crate::win::shell::user_temp(Some(t.0)),
            None => std::env::var_os("PUBLIC").map(std::path::PathBuf::from).unwrap_or_else(|| "C:\\Users\\Public".into()),
        }
    };
    crate::files::stage_root(&temp)
}

/// What the viewer may browse on this PC: the signed-in user's folders and the drives, read as
/// that user (the system host impersonates them; at the sign-in screen, nothing).
#[cfg(windows)]
pub(crate) fn browse() -> std::sync::Arc<crate::files::Browse> {
    struct Impersonating;
    impl Drop for Impersonating {
        fn drop(&mut self) {
            unsafe {
                let _ = windows::Win32::Security::RevertToSelf();
            }
        }
    }
    std::sync::Arc::new(crate::files::Browse {
        places: Box::new(|| match system_mode() {
            false => crate::win::shell::browse_places(None),
            true => service::user_token().map(|t| crate::win::shell::browse_places(Some(t.0))).unwrap_or_default(),
        }),
        access: Box::new(|| {
            if !system_mode() {
                return Ok(Box::new(()));
            }
            let t = service::user_token().ok_or("对方电脑还没有用户登录，不能浏览文件")?;
            unsafe { windows::Win32::Security::ImpersonateLoggedOnUser(t.0) }
                .map_err(|e| format!("无法以登录用户的身份读取文件：{e}"))?;
            Ok(Box::new(Impersonating))
        }),
    })
}

/// Shows a received file in Explorer, on this PC's screen (the viewer sees it there).
#[cfg(windows)]
pub(crate) fn reveal(p: &std::path::Path) {
    if !system_mode() {
        return crate::win::shell::reveal(p);
    }
    // Explorer as the signed-in user, not as SYSTEM.
    if let Err(e) = service::run_as_user(&crate::win::shell::reveal_command(p)) {
        log(format!("can't show {} in Explorer: {e:#}", p.display()));
    }
}

/// Files and folders copied in Explorer.
#[cfg(windows)]
pub(crate) fn clipboard_files() -> Vec<std::path::PathBuf> {
    crate::win::shell::clipboard_files()
}

#[cfg(windows)]
/// Grants SYSTEM / Administrators / interactive desktop users local COM access so Explorer in
/// the user's session can read virtual clipboard `IDataObject` / `IStream` served by `--system-host`.
fn ensure_com_security() {
    use std::sync::Once;
    use windows::Win32::Security::{
        AddAccessAllowedAce, CreateWellKnownSid, InitializeAcl, InitializeSecurityDescriptor,
        SetSecurityDescriptorDacl, SetSecurityDescriptorGroup, SetSecurityDescriptorOwner,
        WinBuiltinAdministratorsSid, WinInteractiveSid, WinLocalSystemSid, ACE_REVISION, ACL,
        PSECURITY_DESCRIPTOR, PSID, SECURITY_DESCRIPTOR,
    };
    use windows::Win32::System::Com::{
        CoIncrementMTAUsage, CoInitializeEx, CoInitializeSecurity, CoUninitialize, COINIT_MULTITHREADED, EOAC_NONE,
        RPC_C_AUTHN_LEVEL_CONNECT, RPC_C_IMP_LEVEL_IMPERSONATE,
    };
    const ACL_REV: ACE_REVISION = ACE_REVISION(2);
    const SECURITY_DESCRIPTOR_REVISION: u32 = 1;
    const COM_RIGHTS_EXECUTE_LOCAL: u32 = 0x1 | 0x2;
    static ONCE: Once = Once::new();
    // Only the system host needs it (Explorer runs as another account). On a thread of its own:
    // CoInitializeSecurity needs COM started on the calling thread (it failed with
    // CO_E_NOTINITIALIZED from the main thread), and the main thread may want another apartment.
    if !system_mode() {
        return;
    }
    ONCE.call_once(|| {
        let _ = std::thread::Builder::new().name("com-security".into()).spawn(set_com_security).map(|t| t.join());
    });
    unsafe fn set_com_security_inner() {
        let well_known = |kind| -> Option<Vec<u8>> {
            let mut len = 68u32;
            let mut buf = vec![0u8; len as usize];
            if CreateWellKnownSid(kind, None, PSID(buf.as_mut_ptr() as *mut _), &mut len).is_ok() {
                buf.truncate(len as usize);
                Some(buf)
            } else {
                None
            }
        };
        let (Some(sys_sid), Some(adm_sid), Some(int_sid)) = (
            well_known(WinLocalSystemSid),
            well_known(WinBuiltinAdministratorsSid),
            well_known(WinInteractiveSid),
        ) else {
            return;
        };
        let mut acl_buf = [0u8; 256];
        let acl = acl_buf.as_mut_ptr() as *mut ACL;
        if InitializeAcl(acl, acl_buf.len() as u32, ACL_REV).is_err() {
            return;
        }
        for sid in [&sys_sid, &adm_sid, &int_sid] {
            if AddAccessAllowedAce(acl, ACL_REV, COM_RIGHTS_EXECUTE_LOCAL, PSID(sid.as_ptr() as *mut _)).is_err() {
                return;
            }
        }
        let mut sd = SECURITY_DESCRIPTOR::default();
        let psd = PSECURITY_DESCRIPTOR(&mut sd as *mut _ as *mut _);
        if InitializeSecurityDescriptor(psd, SECURITY_DESCRIPTOR_REVISION).is_err()
            || SetSecurityDescriptorOwner(psd, PSID(sys_sid.as_ptr() as *mut _), false).is_err()
            || SetSecurityDescriptorGroup(psd, PSID(sys_sid.as_ptr() as *mut _), false).is_err()
            || SetSecurityDescriptorDacl(psd, true, Some(acl), false).is_err()
        {
            return;
        }
        let hr = CoInitializeSecurity(
            psd,
            -1,
            None,
            None,
            RPC_C_AUTHN_LEVEL_CONNECT,
            RPC_C_IMP_LEVEL_IMPERSONATE,
            None,
            EOAC_NONE,
            None,
        );
        match hr {
            Ok(()) => log("com security: Explorer in the user's session may read offered files"),
            Err(e) => log(format!("com security: {e}")),
        }
    }
    fn set_com_security() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            // Keeps the multithreaded apartment, and with it these settings, for the process's
            // life after this thread is gone.
            let _ = CoIncrementMTAUsage();
            set_com_security_inner();
            CoUninitialize();
        }
    }
}

#[cfg(windows)]
fn process_setup() {
    unsafe {
        use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
        // Physical pixels everywhere (capture, cursor, SendInput).
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        windows::Win32::Media::timeBeginPeriod(1);
    }
    ensure_com_security();
}

/// Starts the host (UDP, discovery, TCP accept loop) and returns once it is listening.
pub fn start(opts: HostOptions) -> Result<Arc<Server>> {
    process_setup();
    if LOG.lock().unwrap().is_none() {
        open_log();
    }
    // Staged by a session that did not end cleanly.
    crate::files::clean_stage(&user_stage());
    let udp = udp::Udp::bind(opts.port + 1)?;
    udp.start();
    let listener = TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], opts.port)))
        .with_context(|| format!("TCP 端口 {} 已被占用（另一个被控端在运行？）", opts.port))?;
    let name = machine_name();
    let enabled = Arc::new(AtomicBool::new(true));
    let server = Arc::new(Server {
        password: Mutex::new(opts.password.clone()),
        name: name.clone(),
        udp,
        enabled: enabled.clone(),
        current: Mutex::new(None),
        on_status: Mutex::new(None),
        opts,
    });
    let port = server.opts.port;
    if let Err(e) = start_discovery(port + 2, port, name.clone(), enabled) {
        log(format!("discovery responder: {e:#}"));
    }
    let s = server.clone();
    std::thread::Builder::new().name("host-accept".into()).spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            if !s.enabled.load(Relaxed) {
                continue; // dropped: the viewer sees the connection closed
            }
            let s = s.clone();
            let _ = std::thread::Builder::new().name("host-session".into()).spawn(move || session::run(s, stream));
        }
    })?;
    let ds = displays::all();
    log(format!(
        "uulan host \"{name}\" listening on TCP {port} / UDP {} (discovery {}), {} display(s): {}",
        port + 1,
        port + 2,
        ds.len(),
        ds.iter().map(|d| format!("{} {}×{} [{}]", d.name, d.width(), d.height(), d.adapter)).collect::<Vec<_>>().join(", ")
    ));
    Ok(server)
}

/// Command-line host: runs until the process is killed.
pub fn run(opts: HostOptions) -> Result<()> {
    let _server = start(opts)?;
    loop {
        std::thread::park();
    }
}

/// --host-switch-test [rounds] [ms]: what switching displays does to the pipeline, without a
/// viewer. Alternates between the displays; each round opens the capture and an encoder (odd
/// rounds a second, smaller one, like a window-sized stream), keeps the encoder busy for `ms`
/// and closes everything, logging the times to %APPDATA%\uulan\switch-test.log (not
/// host.log: a running host is writing that one).
#[cfg(windows)]
pub fn switch_test(rounds: u32, ms: u64) {
    use std::sync::atomic::{AtomicU32, AtomicU64};
    use std::time::{Duration, Instant};
    process_setup();
    open_log_named("switch-test.log");
    let _com = crate::win::ComGuard::init();
    let _mf = crate::win::MfGuard::startup();
    let ds = displays::all();
    if ds.is_empty() {
        return log("no displays");
    }
    let out_frames = Arc::new(AtomicU64::new(0));
    let round = |i: u32| -> Result<()> {
        let d = &ds[i as usize % ds.len()];
        let t0 = Instant::now();
        let mut cap = capture::Capture::new(d)?;
        let cap_ms = t0.elapsed().as_millis();
        let mut sizes = vec![cap.native];
        if i % 2 == 1 {
            sizes.push(((cap.native.0 * 4 / 5) & !1, (cap.native.1 * 4 / 5) & !1));
        }
        for size in sizes {
            let n = out_frames.clone();
            let out: encoder::Output = Arc::new(move |_e| {
                n.fetch_add(1, Relaxed);
            });
            let before = out_frames.load(Relaxed);
            let t1 = Instant::now();
            let enc = encoder::Encoder::new(
                &cap.device,
                cap.vendor,
                size.0,
                size.1,
                144,
                50_000,
                true,
                false,
                Arc::new(AtomicU32::new(1)),
                out,
                Arc::new(encoder::EncStats::default()),
            )?;
            let enc_ms = t1.elapsed().as_millis();
            let end = Instant::now() + Duration::from_millis(ms);
            let mut submitted = 0u32;
            while Instant::now() < end {
                let fresh = cap.acquire(4)?;
                // A still screen gives no new images: re-send the last one, so frames are always
                // in flight when the encoder is closed (the case that crashed).
                let t = fresh.or_else(|| cap.has_image().then(crate::net::now_us));
                if let Some(t) = t {
                    if enc.wait_ready(Duration::from_millis(4)) {
                        let tex = cap.convert(size.0, size.1, false)?;
                        enc.submit(&tex, t)?;
                        submitted += 1;
                    }
                }
            }
            let t2 = Instant::now();
            drop(enc);
            log(format!(
                "round {i}: {} {}x{}: capture {cap_ms} ms ({}), encoder {enc_ms} ms, {submitted} in / {} out, close {} ms",
                d.name,
                size.0,
                size.1,
                cap.setup,
                out_frames.load(Relaxed) - before,
                t2.elapsed().as_millis()
            ));
        }
        let t3 = Instant::now();
        drop(cap);
        let ms = t3.elapsed().as_millis();
        if ms > 20 {
            log(format!("round {i}: capture closed in {ms} ms"));
        }
        Ok(())
    };
    let t = Instant::now();
    for i in 0..rounds {
        if let Err(e) = round(i) {
            log(format!("round {i} FAILED: {e:#}"));
        }
    }
    log(format!("done: {rounds} rounds in {:.1} s", t.elapsed().as_secs_f64()));
}

/// --host-probe: what this PC can capture and encode.
#[cfg(windows)]
pub fn probe() {
    process_setup();
    open_log();
    let _com = crate::win::ComGuard::init();
    let _mf = crate::win::MfGuard::startup();
    for d in displays::all() {
        log(format!(
            "display {} \"{}\" {} {}×{} at ({},{}){} on {} (vendor {:04X})",
            d.id,
            d.name,
            d.device,
            d.width(),
            d.height(),
            d.rect.left,
            d.rect.top,
            if d.main { " main" } else { "" },
            d.adapter,
            d.vendor
        ));
        match capture::Capture::new(&d) {
            Ok(c) => log(format!(
                "    capture ok on {} native {}×{}, AYUV (4:4:4) conversion {}",
                c.adapter,
                c.native.0,
                c.native.1,
                c.can_output(windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_AYUV, c.native)
            )),
            Err(e) => log(format!("    capture FAILED: {e:#}")),
        }
    }
    for e in encoder::describe() {
        log(format!("encoder {e}"));
    }
    log(format!("viewer HEVC 4:4:4: {}", crate::win::d3d11va::describe_444()));
}

fn start_discovery(port: u16, tcp_port: u16, name: String, enabled: Arc<AtomicBool>) -> Result<()> {
    let s = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))?;
    let _ = s.set_reuse_address(true);
    s.bind(&SocketAddr::from(([0, 0, 0, 0], port)).into())?;
    let sock: std::net::UdpSocket = s.into();
    std::thread::Builder::new().name("host-discovery".into()).spawn(move || {
        let mut buf = [0u8; 512];
        loop {
            let Ok((n, from)) = sock.recv_from(&mut buf) else { continue };
            let mut r = Reader::new(&buf[..n]);
            if r.u16() != Some(MAGIC) || r.u8() != Some(D_REQUEST) || !enabled.load(Relaxed) {
                continue;
            }
            let mut w = Writer::with_capacity(256);
            w.udp_header(D_REPLY, 0, 0).u16(VERSION).u16(tcp_port).str8(&name);
            write_displays(&mut w, &displays::infos(&displays::all()));
            // Trailer: this PC's IPv4 addresses and link kind (1 wired, 2 Wi-Fi), then the OS.
            let links: Vec<_> = crate::discovery::local_links().into_iter().take(16).collect();
            w.u8(links.len() as u8);
            for (ip, kind) in links {
                w.bytes(&ip.octets()).u8(kind);
            }
            w.u8(HOST_OS);
            let _ = sock.send_to(&w.0, from);
        }
    })?;
    Ok(())
}

/// The OS byte this host announces in HelloAck and in discovery replies.
#[cfg(windows)]
const HOST_OS: u8 = OS_WINDOWS;
#[cfg(target_os = "linux")]
const HOST_OS: u8 = OS_LINUX;

/// The name the viewer shows for this PC.
#[cfg(windows)]
fn machine_name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows".into())
}

#[cfg(target_os = "linux")]
fn machine_name() -> String {
    // The distribution's own name is friendlier than the kernel hostname in a LAN list, and it is
    // what a person recognises when picking a machine; the hostname is the fallback.
    let pretty = std::fs::read_to_string("/etc/os-release").ok().and_then(|t| {
        t.lines()
            .find_map(|l| l.strip_prefix("PRETTY_NAME="))
            .map(|v| v.trim_matches('"').to_string())
    });
    let host = std::fs::read_to_string("/etc/hostname").map(|s| s.trim().to_string()).ok().filter(|s| !s.is_empty());
    match (host, pretty) {
        (Some(h), Some(_)) => h,
        (None, Some(p)) => p,
        (Some(h), None) => h,
        (None, None) => std::env::var("HOSTNAME").unwrap_or_else(|_| "Linux".into()),
    }
}

// ---------------------------------------------------------------------------------------------
// Linux: the same four file helpers, without the Windows impersonation machinery.
// ---------------------------------------------------------------------------------------------

/// Where files from the viewer go: `~/Downloads` (created on first use).
#[cfg(target_os = "linux")]
pub(crate) fn user_downloads() -> std::path::PathBuf {
    let home = home_dir();
    let dl = home.join("Downloads");
    let _ = std::fs::create_dir_all(&dl);
    dl
}

/// Where files the viewer pastes are staged: the same downloads folder, so a paste lands
/// somewhere the user can find afterwards even if the paste itself does not happen.
#[cfg(target_os = "linux")]
pub(crate) fn user_stage() -> std::path::PathBuf {
    crate::files::stage_root(&user_downloads())
}

#[cfg(target_os = "linux")]
fn home_dir() -> std::path::PathBuf {
    std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap_or_else(|| "/tmp".into())
}

/// What the viewer may browse on this PC: the home folder and the mounted filesystems.
#[cfg(target_os = "linux")]
pub(crate) fn browse() -> std::sync::Arc<crate::files::Browse> {
    use crate::files::{DirEntry, EntryKind};
    std::sync::Arc::new(crate::files::Browse {
        places: Box::new(|| {
            let mut v = Vec::new();
            let home = home_dir();
            let mut place = |name: &str, sub: Option<&str>| {
                let p = match sub {
                    Some(s) => home.join(s),
                    None => home.clone(),
                };
                if p.is_dir() {
                    v.push(DirEntry {
                        name: name.into(),
                        path: p.to_string_lossy().into_owned(),
                        kind: EntryKind::Place,
                        size: 0,
                        modified_ms: 0,
                    });
                }
            };
            place("主目录", None);
            place("桌面", Some("Desktop"));
            place("文档", Some("Documents"));
            place("下载", Some("Downloads"));
            // Mounted volumes, as the "drives" of this PC.
            if let Ok(text) = std::fs::read_to_string("/proc/mounts") {
                let mut seen = std::collections::HashSet::new();
                for line in text.lines() {
                    let mut it = line.split_whitespace();
                    let Ok(mount) = it.nth(1).ok_or(()) else { continue };
                    let fstype = match it.next() {
                        Some(f) => f,
                        None => continue,
                    };
                    if !matches!(fstype, "ext4" | "ext3" | "btrfs" | "xfs" | "vfat" | "exfat" | "ntfs" | "ntfs3" | "f2fs")
                        || seen.contains(mount)
                        || mount == "/"
                    {
                        continue;
                    }
                    seen.insert(mount.to_string());
                    v.push(DirEntry {
                        name: mount.to_string(),
                        path: mount.to_string(),
                        kind: EntryKind::Drive,
                        size: 0,
                        modified_ms: 0,
                    });
                }
            }
            v
        }),
        access: Box::new(|| Ok(Box::new(()))),
    })
}

/// Shows a received file in the desktop's file manager.
#[cfg(target_os = "linux")]
pub(crate) fn reveal(p: &std::path::Path) {
    // `xdg-open` on the containing folder is the one call every desktop environment honours.
    let dir = p.parent().unwrap_or(p);
    if let Err(e) = std::process::Command::new("xdg-open").arg(dir).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn() {
        log(format!("can't show {} in the file manager: {e}", dir.display()));
    }
}

/// Files and folders copied in the file manager: the `text/uri-list` of the clipboard.
#[cfg(target_os = "linux")]
pub(crate) fn clipboard_files() -> Vec<std::path::PathBuf> {
    crate::host::clipboard::copied_files()
}

/// Linux has no per-process DPI awareness switch and no COM to set up: XShm and the portal both
/// work in physical device pixels already.
#[cfg(target_os = "linux")]
fn process_setup() {}

/// `--host-probe` on Linux: displays, capture backends, encoders.
#[cfg(target_os = "linux")]
pub fn probe() {
    open_log();
    log(format!("session: {}", match displays::server() {
        displays::Server::X11 => "X11",
        displays::Server::Wayland => "Wayland",
    }));
    for d in displays::all() {
        log(format!(
            "display {} \"{}\" {} {}×{} at ({},{}){} on {} (vendor {:04X})",
            d.id, d.name, d.device, d.width(), d.height(), d.rect.left, d.rect.top,
            if d.main { " main" } else { "" }, d.adapter, d.vendor
        ));
        match capture::Capture::new(&d) {
            Ok(c) => {
                log(format!("    capture ok: {} native {}×{}", c.setup, c.native.0, c.native.1));
                drop(c);
            }
            Err(e) => log(format!("    capture FAILED: {e:#}")),
        }
    }
    for e in encoder::describe() {
        log(format!("encoder {e}"));
    }
    log(format!("input backend: {}", crate::host::input::describe()));
}
