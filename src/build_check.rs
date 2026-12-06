//! Decide whether it is safe to patch this game executable.
//!
//! Every hook address and data address in `game.rs` belongs to one exact game build. The game
//! updates about weekly (community digest), and patching a different build writes into unknown
//! code. So: SHA-256 the exe, and patch only builds listed here. `allow_unknown_build` lets a
//! player try an unlisted build when every code signature still matches.

use std::path::Path;

use sha2::{Digest, Sha256};

pub struct KnownBuild {
    pub sha256: &'static str,
    pub version: &'static str,
}

/// Builds whose addresses in `game.rs` were verified. Add a row per supported build
/// (tools/zar_port.py prints the row for a new exe).
pub const KNOWN_BUILDS: &[KnownBuild] = &[KnownBuild {
    sha256: "e5ccb4af55455cd8a439841983491ad708cc575b9c85067f59c3b4daed72d36a",
    version: "v0.45.1-5-ge8c1348dd",
}];

pub enum Verdict {
    Known(&'static KnownBuild),
    Unknown(String),
    Unreadable(String),
}

pub fn identify(exe: &Path) -> Verdict {
    let bytes = match std::fs::read(exe) {
        Ok(b) => b,
        Err(e) => return Verdict::Unreadable(e.to_string()),
    };
    let hex: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
    match KNOWN_BUILDS.iter().find(|k| k.sha256 == hex) {
        Some(k) => Verdict::Known(k),
        None => Verdict::Unknown(hex),
    }
}

/// A non-blocking notice for the player (runs on its own thread so the game keeps starting).
pub fn notify_player(text: String) {
    std::thread::spawn(move || {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONWARNING, MB_OK, MessageBoxW};
        let body: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
        let title: Vec<u16> = "More Players mod".encode_utf16().chain(Some(0)).collect();
        unsafe {
            MessageBoxW(std::ptr::null_mut(), body.as_ptr(), title.as_ptr(), MB_OK | MB_ICONWARNING);
        }
    });
}
