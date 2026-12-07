//! Desktop following — a Windows concept that has no Linux equivalent.
//!
//! Windows has several *desktops* per session (the lock screen, the sign-in screen and UAC
//! prompts live on "Winlogon"; everything else on "Default"), and a thread must be on a desktop
//! to capture or inject into it. Linux has none of that: there is one seat, the lock screen is
//! drawn by the display manager in its own session, and the host is a normal client of the
//! display server.
//!
//! So both functions are no-ops that return "nothing moved". They exist because
//! `host/session.rs` calls them around its cold-start snapshot, and keeping the call sites
//! identical is what lets that file be shared.
//!
//! What replaces them in practice: on Wayland, capture goes through the portal, which the user
//! grants once per session; on X11, `XShmGetImage` reads whatever the screen shows.

use std::time::Duration;

/// True if this thread moved to another desktop (never on Linux).
pub fn follow() -> bool {
    false
}

/// `follow()`, rate limited (never on Linux).
pub fn follow_every(_every: Duration) -> bool {
    false
}
