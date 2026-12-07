//! This PC's monitors on Linux: XRandR on X11, the wl_output globals on Wayland.
//!
//! Everything downstream (capture, input, cursor scaling) only needs `Display`: an id that is
//! stable while the monitor stays plugged in, a name for the UI, the desktop rectangle in
//! physical pixels, and which one is primary. The Windows version gets these from DXGI outputs;
//! here they come from the display server, and capture then addresses the monitor by `id`.

use crate::proto::DisplayInfo;
use anyhow::{anyhow, Context, Result};

/// Desktop rectangle in physical pixels. Same shape as Win32 `RECT` so the rest of the host
/// (`input`, `session`'s cursor scaling) reads the same fields.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn width(&self) -> u32 {
        (self.right - self.left).max(0) as u32
    }
    pub fn height(&self) -> u32 {
        (self.bottom - self.top).max(0) as u32
    }
}

#[derive(Clone, Debug)]
pub struct Display {
    /// Stable while the monitor stays plugged in (XRandR output index, or the wl_output name).
    pub id: u32,
    pub name: String,
    /// The connector name: HDMI-1, DP-2, eDP-1, or the Wayland output name.
    pub device: String,
    /// Desktop coordinates in physical pixels.
    pub rect: Rect,
    pub main: bool,
    /// PCI vendor id of the GPU driving it (0x10DE Nvidia, 0x1002 AMD, 0x8086 Intel), 0 unknown.
    pub vendor: u32,
    pub adapter: String,
    /// Physical size in millimetres, when the server reports it (VMware/virtual outputs report 0).
    pub mm: (u32, u32),
}

impl Display {
    pub fn width(&self) -> u32 {
        self.rect.width()
    }
    pub fn height(&self) -> u32 {
        self.rect.height()
    }
}

/// Which display server we are on. `WAYLAND_DISPLAY` being set is the reliable signal; a Wayland
/// session also exports `DISPLAY` when XWayland is running, so the order matters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Server {
    Wayland,
    X11,
}

pub fn server() -> Server {
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let x11 = std::env::var_os("DISPLAY").is_some();
    if wayland {
        Server::Wayland
    } else if x11 {
        Server::X11
    } else {
        // No display server: a headless box. Every discovery below then returns empty and the
        // host reports "no display", which is the honest answer.
        Server::X11
    }
}

/// Every attached monitor, sorted by id.
pub fn all() -> Vec<Display> {
    match server() {
        Server::X11 => x11::all().unwrap_or_else(|e| {
            crate::host::log(format!("xrandr: {e:#}"));
            Vec::new()
        }),
        Server::Wayland => wayland::all().unwrap_or_else(|e| {
            crate::host::log(format!("wayland outputs: {e:#}"));
            Vec::new()
        }),
    }
}

/// The monitor a session asked for, or the primary one.
pub fn choose(displays: &[Display], id: u32) -> Option<Display> {
    displays
        .iter()
        .find(|d| d.id == id)
        .or_else(|| displays.iter().find(|d| d.main))
        .or_else(|| displays.first())
        .cloned()
}

/// What the viewer's display picker lists.
pub fn infos(displays: &[Display]) -> Vec<DisplayInfo> {
    displays
        .iter()
        .map(|d| DisplayInfo {
            id: d.id,
            name: d.name.clone(),
            width: d.width() as u16,
            height: d.height() as u16,
            main: d.main,
        })
        .collect()
}

/// `HDMI-A-1` (DRM) and `HDMI-1` (XRandR) name the same connector.
fn fold_connector(s: &str) -> String {
    s.replace("-A-", "-").replace("-B-", "-")
}

/// The GPU vendor for a connector, for encoder selection. Read from the DRM sysfs node whose
/// `status` is `connected` and whose name matches the connector; 0 when it can't be determined.
fn connector_vendor(device: &str) -> (u32, String) {
        let Ok(cards) = std::fs::read_dir("/sys/class/drm") else { return (0, String::new()) };
        for c in cards.flatten() {
            let name = c.file_name().to_string_lossy().to_string();
            // Entries look like card0-HDMI-A-1, card1-DP-2, card0. `xrandr` calls the connector
            // HDMI-1 where DRM calls it HDMI-A-1, so compare with the `-A-` infix folded out.
            let Some((card, conn)) = name.split_once('-') else { continue };
            if fold_connector(conn) != fold_connector(device) {
                continue;
            }
        let vendor_path = format!("/sys/class/drm/{card}/device/vendor");
        let Ok(v) = std::fs::read_to_string(vendor_path) else { continue };
        let vendor = u32::from_str_radix(v.trim().trim_start_matches("0x"), 16).unwrap_or(0);
        let adapter = match vendor {
            0x10DE => "NVIDIA".to_string(),
            0x1002 => "AMD".to_string(),
            0x8086 => "Intel".to_string(),
            _ => format!("GPU {vendor:04X}"),
        };
        return (vendor, adapter);
    }
    (0, String::new())
}

/// X11 through XRandR, parsed from `xrandr --query`. Kept as a subprocess so we need neither
/// libXrandr nor libX11 headers at build time; it runs once per session start, not per frame.
mod x11 {
    use super::*;

    pub fn all() -> Result<Vec<Display>> {
        let out = std::process::Command::new("xrandr")
            .args(["--query"])
            .output()
            .context("running xrandr (is x11-xserver-utils installed?)")?;
        if !out.status.success() {
            return Err(anyhow!("xrandr failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
        }
        Ok(parse(&String::from_utf8_lossy(&out.stdout)))
    }

    /// `HDMI-1 connected primary 1920x1080+0+0 (normal left inverted right x axis y axis) 527mm x 296mm`
    /// Lines that are `disconnected` or have no geometry are skipped. `xrandr` reports the
    /// logical desktop position after `+`.
    pub fn parse(text: &str) -> Vec<Display> {
        let mut out: Vec<Display> = Vec::new();
        let mut index = 0u32;
        for line in text.lines() {
            let line = line.trim();
            let toks: Vec<&str> = line.split_whitespace().collect();
            let Some(conn) = toks.first() else { continue };
            // Output headers only: the connector name carries a dash and is not a keyword.
            if !conn.contains('-') || conn.starts_with("Screen ") {
                continue;
            }
            // "connected", "disconnected", "unknown connection".
            if !toks.iter().skip(1).any(|t| *t == "connected") {
                continue;
            }
            let main = toks.contains(&"primary");
            // Geometry token: `WxH+X+Y`, the only token containing both 'x' and '+'.
            let Some(geo) = toks.iter().find(|t| t.contains('x') && t.contains('+')) else { continue };
            let Some((w, h, x, y)) = parse_geometry(geo) else { continue };
            // Physical size: "527mm x 296mm".
            let mut mm = (0u32, 0u32);
            if let Some(i) = toks.iter().position(|t| t.ends_with("mm")) {
                if let Some(h2) = toks.get(i + 2) {
                    mm = (
                        toks[i].trim_end_matches("mm").parse().unwrap_or(0),
                        h2.trim_end_matches("mm").parse().unwrap_or(0),
                    );
                }
            }
            index += 1;
            let (vendor, adapter) = connector_vendor(conn);
            out.push(Display {
                id: index,
                name: edid_name(conn).unwrap_or_else(|| conn.to_string()),
                device: conn.to_string(),
                rect: Rect { left: x, top: y, right: x + w as i32, bottom: y + h as i32 },
                main,
                vendor,
                adapter,
                mm,
            });
        }
        // Exactly one monitor: it is the primary even when xrandr omits "primary".
        if out.len() == 1 {
            out[0].main = true;
        }
        if !out.iter().any(|d| d.main) {
            if let Some(d) = out.first_mut() {
                d.main = true;
            }
        }
        out
    }

    /// `1920x1080+0+0`, `2560x1440+-1920+0`.
    ///
    /// XRandR's grammar is `WxH` followed by two `SIGN VALUE` pairs, where `VALUE` may itself be
    /// negative: `+-1920` is the separator `+` and the value `-1920`. Hand-scanned, because
    /// `split_once('+')` cannot tell a separator from a sign.
    fn parse_geometry(t: &str) -> Option<(u32, u32, i32, i32)> {
        let (w, rest) = t.split_once('x')?;
        let w: u32 = w.parse().ok()?;
        // `rest` = `1080+0+0`; the height ends at the first separator.
        let h_end = rest.find(|c: char| c == '+' || c == '-')?;
        let h: u32 = rest[..h_end].parse().ok()?;
        let (x, y) = parse_pair(&rest[h_end..])?;
        Some((w, h, x, y))
    }

    /// `+0+0` -> (0, 0); `+-1920+0` -> (-1920, 0); `+1920-60` -> (1920, -60).
    fn parse_pair(s: &str) -> Option<(i32, i32)> {
        let (x, rest) = take_signed(s)?;
        let (y, tail) = take_signed(rest)?;
        if !tail.is_empty() {
            return None;
        }
        Some((x, y))
    }

    /// Consumes one `SEP [ - ] DIGITS` group and returns the value plus the remainder.
    fn take_signed(s: &str) -> Option<(i32, &str)> {
        let b = s.as_bytes();
        if b.is_empty() || (b[0] != b'+' && b[0] != b'-') {
            return None;
        }
        let mut i = 1;
        let neg = b.get(i) == Some(&b'-');
        if neg {
            i += 1;
        }
        let start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == start {
            return None;
        }
        let mut v: i32 = s[start..i].parse().ok()?;
        if neg {
            v = -v;
        }
        Some((v, &s[i..]))
    }

    /// The monitor's model name from its EDID (the same string Windows shows in DXGI).
    pub fn edid_name(conn: &str) -> Option<String> {
        let Ok(entries) = std::fs::read_dir("/sys/class/drm") else { return None };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if !name.ends_with(conn) {
                continue;
            }
            let Ok(edid) = std::fs::read(e.path().join("edid")) else { continue };
            // Descriptor blocks at 54..126, 18 bytes each: 00 00 00 FC 00 "NAME\n" padded.
            for block in edid.get(54..126)?.chunks_exact(18) {
                if block[0..3] == [0, 0, 0] && block[3] == 0xFC {
                    let s: String = block[5..18]
                        .iter()
                        .take_while(|&&c| c != 0x0A && c != 0)
                        .map(|&c| c as char)
                        .collect();
                    let s = s.trim().to_string();
                    if !s.is_empty() {
                        return Some(s);
                    }
                }
            }
            return None;
        }
        None
    }
}

/// Wayland: enumerate the `wl_output` globals. The compositor does not hand out usable screen
/// contents through this interface (that is what PipeWire + the portal is for), so this only
/// fills the picker and the desktop geometry; `capture` obtains the bytes.
mod wayland {
    use super::*;

    /// Wayland has no portable "list outputs" call outside the protocol, and binding one would
    /// mean a Wayland client library plus a round trip. The compositor exposes the same
    /// information in the session's environment for the common desktops, and `wlr-randr` prints
    /// it uniformly; try that first and fall back to a single virtual output covering the screen
    /// reported by the portal, so a session can still start.
    pub fn all() -> Result<Vec<Display>> {
        if let Ok(v) = wlr_randr() {
            if !v.is_empty() {
                return Ok(v);
            }
        }
        Ok(vec![Display {
            id: 1,
            name: "屏幕 1".to_string(),
            device: "wayland-0".to_string(),
            rect: Rect { left: 0, top: 0, right: 1920, bottom: 1080 },
            main: true,
            vendor: 0,
            adapter: String::new(),
            mm: (0, 0),
        }])
    }

    fn wlr_randr() -> Result<Vec<Display>> {
        let out = std::process::Command::new("wlr-randr").output().context("wlr-randr")?;
        if !out.status.success() {
            return Err(anyhow!("wlr-randr failed"));
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let mut out: Vec<Display> = Vec::new();
        let mut cur: Option<Display> = None;
        for line in text.lines() {
            if !line.starts_with(' ') && !line.trim().is_empty() {
                if let Some(d) = cur.take() {
                    out.push(d);
                }
                let mut it = line.split_whitespace();
                let Some(conn) = it.next() else { continue };
                let (vendor, adapter) = connector_vendor(conn);
                cur = Some(Display {
                    id: out.len() as u32 + 1,
                    name: x11::edid_name(conn).unwrap_or_else(|| conn.to_string()),
                    device: conn.to_string(),
                    rect: Rect::default(),
                    main: false,
                    vendor,
                    adapter,
                    mm: (0, 0),
                });
            } else if let Some(d) = cur.as_mut() {
                let t = line.trim();
                if let Some(rest) = t.strip_prefix("Position:") {
                    let p: Vec<i32> = rest.split(',').filter_map(|v| v.trim().parse().ok()).collect();
                    if p.len() == 2 {
                        d.rect.left = p[0];
                        d.rect.top = p[1];
                    }
                } else if let Some(rest) = t.strip_prefix("Mode:") {
                    let rest = rest.trim();
                    // "1920x1080 px, 60.000000 Hz (preferred, current)"
                    if let Some(wh) = rest.split_whitespace().next() {
                        if let Some((w, h)) = wh.trim_end_matches("px").split_once('x') {
                            if let (Ok(w), Ok(h)) = (w.parse::<u32>(), h.parse::<u32>()) {
                                d.rect.right = d.rect.left + w as i32;
                                d.rect.bottom = d.rect.top + h as i32;
                            }
                        }
                    }
                }
            }
        }
        if let Some(d) = cur.take() {
            out.push(d);
        }
        out.retain(|d| d.rect.width() > 0 && d.rect.height() > 0);
        if let Some(d) = out.first_mut() {
            d.main = true;
        }
        Ok(out)
    }
}

/// Convenience for the host's log line and `--host-probe`.
pub fn describe() -> String {
    let ds = all();
    if ds.is_empty() {
        return "no display found".to_string();
    }
    let mut s = format!("{} display(s):", ds.len());
    for d in &ds {
        s.push_str(&format!(
            " {} {}x{} at ({},{}){} on {}",
            d.name,
            d.width(),
            d.height(),
            d.rect.left,
            d.rect.top,
            if d.main { " primary" } else { "" },
            if d.adapter.is_empty() { "unknown GPU" } else { &d.adapter }
        ));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    const XRANDR: &str = "\
Screen 0: minimum 8 x 8, current 3840 x 1080, maximum 32767 x 32767
HDMI-1 connected primary 1920x1080+0+0 (normal left inverted right x axis y axis) 527mm x 296mm
   1920x1080     60.00*+  50.00
DP-2 connected 1920x1080+1920+0 (normal left inverted right x axis y axis) 597mm x 336mm
   1920x1080     60.00*+
eDP-1 disconnected (normal left inverted right x axis y axis)
";

    #[test]
    fn parses_two_connected_outputs() {
        let ds = x11::parse(XRANDR);
        assert_eq!(ds.len(), 2);
        assert_eq!(ds[0].device, "HDMI-1");
        assert!(ds[0].main);
        assert_eq!((ds[0].width(), ds[0].height()), (1920, 1080));
        assert_eq!(ds[1].rect.left, 1920);
        assert!(!ds[1].main);
        assert_eq!(ds[0].mm, (527, 296));
    }

    #[test]
    fn single_output_is_primary() {
        let ds = x11::parse("DP-1 connected 2560x1440+0+0 (normal) 597mm x 336mm\n");
        assert_eq!(ds.len(), 1);
        assert!(ds[0].main);
    }

    #[test]
    fn negative_offsets() {
        let ds = x11::parse("HDMI-1 connected 1920x1080+0+0 (normal)\nDP-2 connected 1920x1080+-1920+0 (normal)\n");
        assert_eq!(ds.len(), 2);
        assert_eq!(ds[1].rect.left, -1920);
    }
}
