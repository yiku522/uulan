//! Clipboard sync on Linux.
//!
//! There is no `AddClipboardFormatListener` here: a clipboard is a *selection* owned by a client,
//! and watching it means either running an X11 event loop (`XConvertSelection` on
//! `CLIPBOARD_MANAGER`) or asking a helper. Both desktops already ship one, and wayland has no
//! other route at all, so this drives `xclip` / `wl-clipboard`:
//!
//! * text both ways (`xclip -o -selection clipboard` and `wl-paste` / `wl-copy**)
//! * `text/uri-list` files, i.e. what a file manager puts on the clipboard when you press Ctrl+C
//!
//! Polling every 250 ms is what every cross-desktop clipboard tool does too; it costs a subprocess
//! per poll, so it stays off unless the viewer asked for clipboard sync.
//!
//! The contract matches the Windows module: `start(files, send) -> Arc<Clipboard>` with `apply`,
//! `offer_files`, `withdraw_files`, `paste_files` and `stop`.

use crate::files::ClipFiles;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;

type Then = Box<dyn FnOnce() + Send>;

/// What changed on this PC's clipboard.
pub enum Copied {
    Text(String),
    Files(Vec<PathBuf>),
    ClearFiles,
}

/// The file-list clipboard format needs the viewer to be able to read files on demand; on Linux
/// the files are read directly, so offering them is just "put their paths on the clipboard".
pub struct ClipLink;

pub struct Clipboard {
    /// Text we last saw, so our own write does not come back as a change.
    last: Mutex<String>,
    running: Arc<AtomicBool>,
    /// Bumped so a stale `paste_files` closure does not fire after a newer copy.
    gen: AtomicU64,
}

/// Where the clipboard helper comes from: Wayland has `wl-copy`, X11 has `xclip`.
fn tools() -> Option<(Tool, Tool)> {
    if std::env::var_os("WAYLAND_DISPLAY").is_some() && which("wl-paste") && which("wl-copy") {
        return Some((Tool::WlPaste, Tool::WlCopy));
    }
    if which("xclip") {
        return Some((Tool::Xclip, Tool::Xclip));
    }
    if which("wl-paste") && which("wl-copy") {
        return Some((Tool::WlPaste, Tool::WlCopy));
    }
    None
}

#[derive(Clone, Copy)]
enum Tool {
    Xclip,
    WlPaste,
    WlCopy,
}

fn which(bin: &str) -> bool {
    Command::new("sh")
        .arg("-c")
        .arg(format!("command -v {bin} >/dev/null 2>&1"))
        .status()
        .is_ok_and(|s| s.success())
}

fn read_text(t: Tool) -> Option<String> {
    let out = match t {
        Tool::Xclip => Command::new("xclip").args(["-o", "-selection", "clipboard"]).stderr(Stdio::null()).output(),
        Tool::WlPaste => Command::new("wl-paste").arg("--no-newline").stderr(Stdio::null()).output(),
        Tool::WlCopy => return None,
    }
    .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

/// The `text/uri-list` on the clipboard, as local paths.
pub fn copied_files() -> Vec<PathBuf> {
    let Some((paste, _)) = tools() else { return Vec::new() };
    let out = match paste {
        Tool::Xclip => Command::new("xclip").args(["-o", "-selection", "clipboard", "-t", "text/uri-list"]).stderr(Stdio::null()).output(),
        Tool::WlPaste => Command::new("wl-paste").args(["--type", "text/uri-list"]).stderr(Stdio::null()).output(),
        Tool::WlCopy => return Vec::new(),
    };
    let Ok(out) = out else { return Vec::new() };
    if !out.status.success() {
        return Vec::new();
    }
    parse_uri_list(&String::from_utf8_lossy(&out.stdout))
}

/// `file:///home/me/a.txt` lines (comments start with `#`) to local paths.
fn parse_uri_list(text: &str) -> Vec<PathBuf> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| l.strip_prefix("file://"))
        .map(|p| {
            // Percent escapes are what file managers write for spaces and non-ASCII names.
            let bytes = p.as_bytes();
            let mut out = Vec::with_capacity(bytes.len());
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'%' && i + 2 < bytes.len() {
                    if let Ok(b) = u8::from_str_radix(&p[i + 1..i + 3], 16) {
                        out.push(b);
                        i += 3;
                        continue;
                    }
                }
                out.push(bytes[i]);
                i += 1;
            }
            PathBuf::from(String::from_utf8_lossy(&out).into_owned())
        })
        .filter(|p| p.exists())
        .collect()
}

fn write_text(t: Tool, text: &str) -> bool {
    use std::io::Write;
    let mut cmd = match t {
        Tool::Xclip => {
            let mut c = Command::new("xclip");
            c.args(["-i", "-selection", "clipboard"]);
            c
        }
        Tool::WlCopy => Command::new("wl-copy"),
        Tool::WlPaste => return false,
    };
    let Ok(mut child) = cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() else {
        return false;
    };
    let ok = child.stdin.as_mut().is_some_and(|si| si.write_all(text.as_bytes()).is_ok());
    // xclip stays alive holding the selection; wl-copy exits. Killing xclip immediately would
    // drop the selection, so it is left to be replaced by the next copy.
    if matches!(t, Tool::WlCopy) {
        let _ = child.wait();
    }
    ok
}

fn write_files(t: Tool, paths: &[PathBuf]) -> bool {
    use std::io::Write;
    let list: String = paths
        .iter()
        .map(|p| format!("file://{}\r\n", p.to_string_lossy().replace(' ', "%20")))
        .collect();
    let mut cmd = match t {
        Tool::Xclip => {
            let mut c = Command::new("xclip");
            c.args(["-i", "-selection", "clipboard", "-t", "text/uri-list"]);
            c
        }
        Tool::WlCopy => {
            let mut c = Command::new("wl-copy");
            c.args(["--type", "text/uri-list"]);
            c
        }
        Tool::WlPaste => return false,
    };
    let Ok(mut child) = cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() else {
        return false;
    };
    let ok = child.stdin.as_mut().is_some_and(|si| si.write_all(list.as_bytes()).is_ok());
    if matches!(t, Tool::WlCopy) {
        let _ = child.wait();
    }
    ok
}

impl Clipboard {
    /// Text from the viewer.
    pub fn apply(&self, text: String) {
        self.gen.fetch_add(1, Relaxed);
        let Some((_, copy)) = tools() else {
            crate::host::log("clipboard: no xclip / wl-clipboard installed");
            return;
        };
        *self.last.lock().unwrap() = text.clone();
        if !write_text(copy, &text) {
            crate::host::log("clipboard: writing the text failed");
        }
    }

    /// Files copied on the viewer. On Linux there is nothing to virtualise: the paths exist on
    /// the host's filesystem already (the viewer reads them over the file channel).
    pub fn offer_files(&self, clip: ClipFiles, _link: ClipLink) {
        self.gen.fetch_add(1, Relaxed);
        let Some((_, copy)) = tools() else { return };
        // `tops` carries names, not paths (the host's own copier keeps the paths); the files were
        // staged under the host's stage folder by the session before this call.
        let paths: Vec<PathBuf> = clip
            .tops
            .iter()
            .map(|(name, _)| crate::host::user_stage().join(name))
            .filter(|p| p.exists())
            .collect();
        if !paths.is_empty() {
            let _ = write_files(copy, &paths);
        }
    }

    pub fn withdraw_files(&self) {
        self.gen.fetch_add(1, Relaxed);
    }

    /// Files from the viewer: put them on the clipboard, then send Ctrl+V to whatever has focus.
    pub fn paste_files(&self, paths: Vec<PathBuf>, then: Then) {
        let gen = self.gen.fetch_add(1, Relaxed) + 1;
        let Some((_, copy)) = tools() else {
            crate::host::log("clipboard: no xclip / wl-clipboard installed, pasting the paths as text");
            self.apply(paths.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>().join("\n"));
            then();
            return;
        };
        let _ = write_files(copy, &paths);
        // The receiving app reads the selection asynchronously; a short delay is what makes this
        // reliable with both X11 and Wayland clipboard owners.
        std::thread::sleep(Duration::from_millis(60));
        if self.gen.load(Relaxed) == gen {
            then();
        }
    }

    pub fn stop(&self) {
        self.running.store(false, Relaxed);
        self.gen.fetch_add(1, Relaxed);
    }
}

/// Starts the clipboard thread; `send` gets this PC's new clipboard text and file lists.
pub fn start(files: bool, send: impl Fn(Copied) + Send + 'static) -> Arc<Clipboard> {
    let shared = Arc::new(Clipboard {
        last: Mutex::new(String::new()),
        running: Arc::new(AtomicBool::new(true)),
        gen: AtomicU64::new(0),
    });
    let running = shared.running.clone();
    let last = {
        // Seed with what is on the clipboard now, so starting the host does not immediately push
        // an old copy to the viewer.
        let seed = tools().and_then(|(p, _)| read_text(p)).unwrap_or_default();
        Arc::new(Mutex::new(seed))
    };
    *shared.last.lock().unwrap() = last.lock().unwrap().clone();

    let _ = std::thread::Builder::new().name("host-clipboard".into()).spawn(move || {
        let Some((paste, _)) = tools() else {
            crate::host::log("clipboard: install xclip (X11) or wl-clipboard (Wayland) to sync the clipboard");
            return;
        };
        loop {
            if !running.load(Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(250));
            if !running.load(Relaxed) {
                return;
            }
            let text = read_text(paste).unwrap_or_default();
            if text.is_empty() {
                continue;
            }
            if *last.lock().unwrap() == text {
                continue;
            }
            *last.lock().unwrap() = text.clone();
            if files {
                let paths = copied_files();
                if !paths.is_empty() {
                    // A file copy also puts a text form on the clipboard; preferring the file
                    // list is what makes pasting a folder work.
                    send(Copied::Files(paths));
                    continue;
                }
            }
            send(Copied::Text(text));
        }
    });
    shared
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_list() {
        let v = parse_uri_list("# comment\r\nfile:///tmp/a%20b.txt\r\n\r\nfile:///tmp/c\r\nbogus\r\n");
        assert_eq!(v, vec![PathBuf::from("/tmp/a b.txt")]);
    }
}
