//! H.264/HEVC encoding on Linux.
//!
//! The Windows host feeds a hardware MFT with a D3D11 NV12 texture. Linux has no single
//! equivalent that is available on every distribution: VA-API needs libva plus a per-vendor
//! driver, NVENC needs the proprietary driver, and both would require binding large, versioned C
//! structs (`AVCodecContext`, `VADisplay`, ...) whose layout changes between releases.
//!
//! So the encoder drives **ffmpeg as a subprocess**: raw BGRA frames in on stdin, an Annex-B
//! elementary stream out on stdout. That keeps the ABI problem out of this crate entirely, works
//! on every distribution that ships ffmpeg (including the VA-API, NVENC and CPU paths, selected
//! with `UULAN_ENC`), and is still real-time at 1080p with `-tune zerolatency`.
//!
//! Access units are delimited by inserting AUD NALs (`h264_metadata=aud=insert`), which makes the
//! stream splitter exact instead of heuristic: every AU starts with NAL type 9.
//!
//! The contract below is deliberately identical to the Windows encoder's, because
//! `host/session.rs` is shared: `Encoded`, `Output`, `EncStats`, `Encoder::{new, wait_ready,
//! request_keyframe, set_rate, submit}` and the public fields `hevc`, `chroma_444`, `name`.

use crate::net::now_us;
use anyhow::{anyhow, bail, Context, Result};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::host::capture::Frame;

pub struct Encoded {
    pub data: Vec<u8>,
    pub key: bool,
    pub capture_us: u64,
    pub id: u32,
}

pub type Output = Arc<dyn Fn(Encoded) + Send + Sync>;

#[derive(Default)]
pub struct EncStats {
    pub frames: AtomicU64,
    pub keyframes: AtomicU64,
    pub encode_us_sum: AtomicU64,
}

/// ffmpeg's own frame rate for the input side: raw video has no timestamps, so the rate given to
/// `-i` becomes the pipeline's clock and `-r` must agree with it.
const NAL_AUD: u8 = 9;
const NAL_IDR: u8 = 5;
const NAL_SPS: u8 = 7;

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| default.to_string())
}

fn env_on(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| !v.is_empty() && v != "0")
}

/// Which ffmpeg encoder to ask for. `UULAN_ENC=h264_vaapi`, `hevc_nvenc`, `libx264`, ...; the
/// default is the CPU path, which needs nothing but ffmpeg itself.
fn encoder_name(hevc: bool) -> String {
    match std::env::var("UULAN_ENC").ok().filter(|v| !v.is_empty()) {
        Some(n) => n,
        None if hevc => "libx265".into(),
        None => "libx264".into(),
    }
}

pub struct Encoder {
    pub width: u32,
    pub height: u32,
    pub hevc: bool,
    /// Always false here: the scaler and the encoder both work in 4:2:0. The session reads this
    /// to decide whether to advertise 4:4:4, and `Capture::can_output` says no as well.
    pub chroma_444: bool,
    pub name: String,
    inner: Mutex<Inner>,
    /// Frames submitted but not yet emitted; keeps `wait_ready` honest.
    inflight: Mutex<u32>,
    cv: Condvar,
    /// Capture timestamps in submission order, paired with the AUs coming back.
    pending_us: Arc<Mutex<VecDeque<u64>>>,
    next_id: Arc<AtomicU32>,
    out: Output,
    stats: Arc<EncStats>,
    reader: Option<std::thread::JoinHandle<()>>,
}

struct Inner {
    child: Child,
    stdin: Option<ChildStdin>,
    /// Bitrate the current process was started with; `set_rate` restarts above this ratio.
    kbps: u32,
    fps: u32,
    keyframe: bool,
}

impl Encoder {
    /// `device` and `vendor` are the Windows GPU handles; here they only pick the encoder name.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        _device: &crate::host::capture::Device,
        vendor: u32,
        w: u32,
        h: u32,
        fps: u32,
        kbps: u32,
        want_hevc: bool,
        want_444: bool,
        next_id: Arc<AtomicU32>,
        out: Output,
        stats: Arc<EncStats>,
    ) -> Result<Encoder> {
        if want_444 {
            // Nothing on the CPU path produces 4:4:4 at a usable rate; the session falls back to
            // 4:2:0 as soon as `chroma_444` comes back false.
            crate::host::log("4:4:4: not available on the Linux encoder, streaming 4:2:0");
        }
        let name = encoder_name(want_hevc);
        if want_hevc && !ffmpeg_has(&name) {
            crate::host::log(format!("{name} is not in this ffmpeg build; using libx264"));
        }
        let hevc = want_hevc && ffmpeg_has(&name);
        let (w, h) = (w & !1, h & !1);
        let (fps, kbps) = (fps.clamp(1, 240), kbps.max(500));
        let pending_us = Arc::new(Mutex::new(VecDeque::new()));

        let mut enc = Encoder {
            width: w,
            height: h,
            hevc,
            chroma_444: false,
            name: name.clone(),
            inner: Mutex::new(Inner {
                child: Command::new("true").spawn().context("spawning a placeholder process")?,
                stdin: None,
                kbps,
                fps,
                keyframe: true,
            }),
            inflight: Mutex::new(0),
            cv: Condvar::new(),
            pending_us: pending_us.clone(),
            next_id: next_id.clone(),
            out: out.clone(),
            stats: stats.clone(),
            reader: None,
        };
        let (child, stdin, stdout) = spawn_ffmpeg(&name, w, h, fps, kbps, vendor)?;
        enc.inner.lock().unwrap().child = child;
        enc.inner.lock().unwrap().stdin = Some(stdin);
        enc.reader = Some(spawn_reader(stdout, pending_us, next_id, out, stats));
        Ok(enc)
    }

    /// Whether another frame can be handed over now. The pipe itself applies backpressure; this
    /// keeps the capture thread from queueing more than a couple of frames ahead of ffmpeg.
    pub fn wait_ready(&self, d: Duration) -> bool {
        let deadline = Instant::now() + d;
        let mut n = self.inflight.lock().unwrap();
        while *n >= 2 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            n = self.cv.wait_timeout(n, left).unwrap().0;
        }
        true
    }

    /// Asks for an IDR on the next frame. ffmpeg has no runtime hook for this, so the process is
    /// restarted; the first frame of a fresh x264/x265 session is always an IDR.
    pub fn request_keyframe(&self) {
        self.inner.lock().unwrap().keyframe = true;
    }

    /// New target bitrate. A restart is only worth it when the change is large, since it costs a
    /// GOP and a process spawn.
    pub fn set_rate(&self, fps: u32, kbps: u32) {
        let mut g = self.inner.lock().unwrap();
        let ratio = |a: u32, b: u32| if b == 0 { f64::MAX } else { a as f64 / b as f64 };
        if ratio(kbps.max(500), g.kbps) > 1.35 || ratio(g.kbps, kbps.max(500)) > 1.35 || fps != g.fps {
            g.kbps = kbps.max(500);
            g.fps = fps.clamp(1, 240);
            g.keyframe = true;
        }
    }

    /// Hands a BGRA frame to ffmpeg.
    pub fn submit(&self, f: &Frame, capture_us: u64) -> Result<()> {
        if f.data.len() < (self.width * self.height * 4) as usize {
            bail!("frame is {}x{} but the encoder is {}x{}", f.width, f.height, self.width, self.height);
        }
        if self.inner.lock().unwrap().keyframe {
            self.restart()?;
        }
        self.pending_us.lock().unwrap().push_back(capture_us);
        *self.inflight.lock().unwrap() += 1;
        let res = {
            let mut g = self.inner.lock().unwrap();
            match g.stdin.as_mut() {
                Some(si) => si.write_all(&f.data[..(self.width * self.height * 4) as usize]),
                None => Err(std::io::Error::other("encoder stopped")),
            }
        };
        if let Err(e) = res {
            self.pending_us.lock().unwrap().pop_back();
            *self.inflight.lock().unwrap() -= 1;
            return Err(e).context("writing a frame to ffmpeg");
        }
        Ok(())
    }

    /// Replaces the ffmpeg process with a fresh one (keyframe request or a big rate change).
    ///
    /// The old reader thread ends on its own once the replaced process is gone (EOF), so it is
    /// simply detached: `out`, the counters and the timestamp queue are shared, and the new
    /// reader picks up where it left off.
    fn restart(&self) -> Result<()> {
        let (name, w, h, fps, kbps) = {
            let mut g = self.inner.lock().unwrap();
            g.keyframe = false;
            (self.name.clone(), self.width, self.height, g.fps, g.kbps)
        };
        let (child, stdin, stdout) = spawn_ffmpeg(&name, w, h, fps, kbps, 0)?;
        let mut old = {
            let mut g = self.inner.lock().unwrap();
            g.stdin = Some(stdin);
            std::mem::replace(&mut g.child, child)
        };
        // Killing the old process makes it drop whatever was still buffered, so the frames queued
        // for it are stale: they are dropped with it rather than being attributed to the new one.
        let _ = old.kill();
        let _ = old.wait();
        self.pending_us.lock().unwrap().clear();
        *self.inflight.lock().unwrap() = 0;
        self.cv.notify_all();
        let _ = spawn_reader(
            stdout,
            self.pending_us.clone(),
            self.next_id.clone(),
            self.out.clone(),
            self.stats.clone(),
        );
        Ok(())
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        let mut g = self.inner.lock().unwrap();
        g.stdin = None; // EOF: ffmpeg flushes and exits
        let _ = g.child.kill();
        let _ = g.child.wait();
        drop(g);
        if let Some(h) = self.reader.take() {
            let _ = h.join();
        }
    }
}

/// Reader thread: split the Annex-B stream into access units and hand each one to `out`.
fn spawn_reader(
    mut stdout: ChildStdout,
    pending_us: Arc<Mutex<VecDeque<u64>>>,
    next_id: Arc<AtomicU32>,
    out: Output,
    stats: Arc<EncStats>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("host-encoder-out".into())
        .spawn(move || {
            let mut buf: Vec<u8> = Vec::with_capacity(1 << 20);
            let mut chunk = [0u8; 64 * 1024];
            loop {
                match stdout.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    Err(_) => break,
                }
                let t0 = Instant::now();
                // Every access unit ends where the next AUD begins.
                loop {
                    let Some((first, len)) = next_aud(&buf) else { break };
                    let au: Vec<u8> = buf[first..first + len].to_vec();
                    buf.drain(..first + len);
                    let key = has_nal(&au, NAL_IDR) || (has_nal(&au, NAL_SPS) && !has_nal(&au, 1));
                    let capture_us = pending_us.lock().unwrap().pop_front().unwrap_or_else(now_us);
                    let id = next_id.fetch_add(1, Relaxed);
                    stats.frames.fetch_add(1, Relaxed);
                    if key {
                        stats.keyframes.fetch_add(1, Relaxed);
                    }
                    stats.encode_us_sum.fetch_add(t0.elapsed().as_micros() as u64, Relaxed);
                    out(Encoded { data: au, key, capture_us, id });
                }
            }
        })
        .expect("spawning the encoder output thread")
}

/// Start offset and length of the first complete access unit in `buf` (AUD-delimited), if the
/// buffer already holds a following AUD to mark its end.
fn next_aud(buf: &[u8]) -> Option<(usize, usize)> {
    let mut starts = Vec::with_capacity(8);
    let mut i = 0;
    while i + 3 < buf.len() {
        if buf[i] == 0 && buf[i + 1] == 0 && buf[i + 2] == 1 {
            let hdr = i + 3;
            if hdr < buf.len() && buf[hdr] & 0x1f == NAL_AUD {
                starts.push(i);
            }
            i = hdr;
        } else {
            i += 1;
        }
    }
    if starts.len() < 2 {
        return None;
    }
    Some((starts[0], starts[1] - starts[0]))
}

fn has_nal(au: &[u8], kind: u8) -> bool {
    let mut i = 0;
    while i + 3 < au.len() {
        if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
            let hdr = i + 3;
            if hdr < au.len() && (au[hdr] & 0x1f) == kind {
                return true;
            }
            i = hdr;
        } else {
            i += 1;
        }
    }
    false
}

/// `(child, stdin, stdout)` for `ffmpeg -f rawvideo -pix_fmt bgra -s WxH -r FPS -i - ... -f h264 -`.
fn spawn_ffmpeg(name: &str, w: u32, h: u32, fps: u32, kbps: u32, _vendor: u32) -> Result<(Child, ChildStdin, ChildStdout)> {
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-nostdin".into(),
        "-f".into(),
        "rawvideo".into(),
        "-pix_fmt".into(),
        "bgra".into(),
        "-s".into(),
        format!("{w}x{h}"),
        "-r".into(),
        fps.to_string(),
        "-i".into(),
        "pipe:0".into(),
        "-an".into(),
        "-c:v".into(),
        name.to_string(),
    ];
    let is_vaapi = name.contains("vaapi");
    if is_vaapi {
        // VA-API takes the frames on a GPU surface; the upload filter does the conversion.
        args.extend(["-vf".into(), "format=nv12,hwupload".into(), "-vaapi_device".into(), env_or("UULAN_VAAPI", "/dev/dri/renderD128")]);
    } else if name.contains("nvenc") {
        args.extend(["-preset".into(), "p1".into(), "-tune".into(), "ull".into(), "-zerolatency".into(), "1".into()]);
    } else {
        args.extend([
            "-preset".into(),
            env_or("UULAN_PRESET", "ultrafast"),
            "-tune".into(),
            "zerolatency".into(),
            "-pix_fmt".into(),
            "yuv420p".into(),
        ]);
    }
    let gop = env_or("UULAN_GOP", "120");
    args.extend([
        "-b:v".into(),
        format!("{}k", kbps),
        "-maxrate".into(),
        format!("{}k", kbps * 3 / 2),
        "-bufsize".into(),
        format!("{}k", kbps / 2),
        "-g".into(),
        gop,
        "-bf".into(),
        "0".into(),
        "-bsf:v".into(),
        "h264_metadata=aud=insert".into(),
        "-f".into(),
        "h264".into(),
        "pipe:1".into(),
    ]);
    let bin = env_or("UULAN_FFMPEG", "ffmpeg");
    let mut child = Command::new(&bin)
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting {bin} (install ffmpeg, or set UULAN_FFMPEG to its path)"))?;
    let stdin = child.stdin.take().ok_or_else(|| anyhow!("ffmpeg gave no stdin"))?;
    let stdout = child.stdout.take().ok_or_else(|| anyhow!("ffmpeg gave no stdout"))?;
    if let Some(err) = child.stderr.take() {
        std::thread::Builder::new().name("host-encoder-err".into()).spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(err).lines().map_while(Result::ok) {
                if !line.trim().is_empty() {
                    crate::host::log(format!("encoder: {line}"));
                }
            }
        })?;
    }
    Ok((child, stdin, stdout))
}

/// Whether this ffmpeg build has `name` (checked once; `--host-probe` shows the list).
fn ffmpeg_has(name: &str) -> bool {
    use std::sync::OnceLock;
    static LIST: OnceLock<Vec<String>> = OnceLock::new();
    LIST.get_or_init(|| describe()).iter().any(|l| l.split_whitespace().next() == Some(name))
}

/// Encoders this machine offers (for `--host-probe`).
pub fn describe() -> Vec<String> {
    let bin = env_or("UULAN_FFMPEG", "ffmpeg");
    let Ok(out) = Command::new(&bin).args(["-hide_banner", "-encoders"]).output() else {
        return vec![format!("ffmpeg not found ({bin}); install it to stream from this PC")];
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut v = Vec::new();
    for line in text.lines() {
        let t = line.trim_start();
        if t.starts_with('V') && (t.contains("h264") || t.contains("hevc")) {
            v.push(t.to_string());
        }
    }
    if v.is_empty() {
        v.push(format!("{bin}: no H.264/HEVC encoder in this build"));
    }
    v
}

/// Cheap probe used by the session (`can_output` on the Windows side): 4:4:4 is never offered.
pub fn supports_444() -> bool {
    env_on("UULAN_444")
}
