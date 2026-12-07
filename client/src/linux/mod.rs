//! `--host` on Linux: the command line that starts the host without the main window.
//!
//! The host itself lives in `host/` — the same session loop, rate control and UDP sender the
//! Windows host uses — with the six platform modules swapped for their Linux versions
//! (`host/linux/`). This module is only the entry point the CLI reaches.

use crate::host::{self, HostOptions};
use anyhow::{Context, Result};

/// `--host --password PW [--port N] [--max-fps N]`: share this machine's screen.
///
/// The options mirror the Windows CLI, so scripts and the documented usage stay the same.
pub fn run_host(args: &[String]) -> Result<()> {
    let mut o = HostOptions::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = |name: &str| it.next().cloned().with_context(|| format!("{name} needs a value"));
        match a.as_str() {
            "--port" => o.port = val("--port")?.parse()?,
            "--password" => o.password = val("--password")?,
            "--max-fps" => o.max_fps = val("--max-fps")?.parse()?,
            "--debug" => std::env::set_var("UULAN_ENC_DEBUG", "1"),
            x => anyhow::bail!("unknown host option {x}"),
        }
    }
    if o.password.is_empty() {
        anyhow::bail!("--host needs --password");
    }
    host::run(o)
}

/// The name shown in the UI's title bar and in the LAN device list.
pub fn device_name() -> String {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Linux".into())
}
