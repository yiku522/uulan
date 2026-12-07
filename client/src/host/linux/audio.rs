//! What this PC is playing, as 48 kHz s16 stereo — the Linux counterpart of the WASAPI loopback
//! capture.
//!
//! Both PulseAudio and PipeWire's PulseAudio server expose every output's *monitor* source:
//! recording from `@DEFAULT_MONITOR@` gives exactly what goes to the speakers. `parec` is the
//! recorder, `pacat` is the same tool under its other name; either ships with every desktop that
//! has sound (pipewire-pulse provides it too).
//!
//! Packets are 5 ms, the size the Windows host uses, so the viewer's jitter buffer behaves the
//! same regardless of which side is the host.

use crate::net::now_us;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::Duration;

const RATE: u32 = 48_000;
const CHANNELS: u32 = 2;
/// Frames per packet (5 ms).
const PACKET: usize = 240;

/// `sink(interleaved stereo pcm, capture_us)`.
pub fn run(stop: &AtomicBool, sink: impl Fn(&[i16], u64)) {
    while !stop.load(Relaxed) {
        if let Err(e) = capture(stop, &sink) {
            crate::host::log(format!("audio capture: {e:#}"));
            for _ in 0..10 {
                if stop.load(Relaxed) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

fn capture(stop: &AtomicBool, sink: &impl Fn(&[i16], u64)) -> anyhow::Result<()> {
    let bin = std::env::var("UULAN_PAREC").unwrap_or_else(|_| "parec".into());
    let bytes_per_packet = PACKET * CHANNELS as usize * 2;
    let mut child = Command::new(&bin)
        .args([
            "--device=@DEFAULT_MONITOR@",
            "--format=s16le",
            &format!("--rate={RATE}"),
            &format!("--channels={CHANNELS}"),
            "--latency-msec=10",
            "--no-remix",
            "--no-remap",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| anyhow::anyhow!("starting {bin} (install pulseaudio-utils or pipewire-pulse): {e}"))?;
    if let Some(err) = child.stderr.take() {
        std::thread::Builder::new().name("host-audio-err".into()).spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(err).lines().map_while(Result::ok) {
                if !line.trim().is_empty() {
                    crate::host::log(format!("audio: {line}"));
                }
            }
        })?;
    }
    let mut out = child.stdout.take().ok_or_else(|| anyhow::anyhow!("no parec stdout"))?;
    let mut buf = vec![0u8; bytes_per_packet];
    let mut pcm = vec![0i16; PACKET * CHANNELS as usize];
    while !stop.load(Relaxed) {
        // Read one packet's worth: parec gives a stream, the viewer wants fixed 5 ms blocks.
        let mut filled = 0;
        let mut ended = false;
        while filled < bytes_per_packet {
            match out.read(&mut buf[filled..]) {
                Ok(0) => {
                    ended = true;
                    break;
                }
                Ok(n) => filled += n,
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(e).map_err(|e| anyhow::anyhow!("reading {bin}: {e}"));
                }
            }
        }
        if ended {
            break;
        }
        for (i, s) in pcm.iter_mut().enumerate() {
            *s = i16::from_le_bytes([buf[i * 2], buf[i * 2 + 1]]);
        }
        sink(&pcm, now_us());
    }
    let _ = child.kill();
    let _ = child.wait();
    Ok(())
}

/// Whether this machine looks like it can record its own output (for `--host-probe`).
pub fn describe() -> String {
    let bin = std::env::var("UULAN_PAREC").unwrap_or_else(|_| "parec".into());
    match Command::new(&bin).arg("--version").output() {
        Ok(o) if o.status.success() => format!("{bin}: {}", String::from_utf8_lossy(&o.stdout).lines().next().unwrap_or("ok").trim()),
        _ => format!("{bin} not found: audio streaming needs pulseaudio-utils or pipewire-pulse"),
    }
}
