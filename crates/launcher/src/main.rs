//! regaliant-launcher: sets up and starts Regaliant, the Demon's Souls PC port, for players.
//!
//! - Game: the game folder, checked when chosen (title, version 01.007.000, the decrypted
//!   executable and libraries, the data folders); what this PC brings; safe mode for one start.
//! - Shaders: the game's shaders prepared ahead, with progress (the first Play prepares them
//!   unless that is turned off).
//! - Saves: the save folder, the backups the game makes and their restore, the PS5 import folder.
//! - Play / Reset settings / Open logs / Join the Discord (the community's invite in the
//!   browser). When the game stops with an error, its last error lines and its log folder are
//!   shown.
//!
//! The settings are the files the game reads (`dsconfig::paths`); the game's own settings are
//! in its menus (SETTINGS > PC).

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
include!("windows_main.rs");
#[cfg(target_os = "linux")]
include!("linux_main.rs");
#[cfg(not(any(windows, target_os = "linux")))]
compile_error!("Regaliant supports Windows and Linux x86-64");
/// Whether the game runs on the native renderer (the default since 2026-12-10, the user: it
/// replaces main's in this line), unless `DS_RENDERER=main` is asked for in the launcher's
/// environment or the player's diagnostics.txt, as the game decides it (`dsport`'s
/// `main_renderer`). Its shaders are prepared by `dsport --native-prepare` (`shaders`).
pub fn native_renderer() -> bool {
    let main = |v: &str| v.trim().eq_ignore_ascii_case("main");
    if let Ok(v) = std::env::var("DS_RENDERER") {
        return !main(&v);
    }
    let file = dsconfig::paths::Paths::current().diagnostics_file().and_then(|f| std::fs::read(f).ok()).map(|b| {
        // (As the game reads it: UTF-16 with a byte-order mark, else UTF-8.)
        if b.starts_with(&[0xFF, 0xFE]) {
            String::from_utf16_lossy(&b[2..].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<u16>>())
        } else {
            String::from_utf8_lossy(&b).into_owned()
        }
    });
    let asked_main = file.is_some_and(|t| t.lines().map(|l| l.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')).filter(|l| !l.starts_with('#')).any(|l| l.split_once('=').is_some_and(|(k, v)| k.trim() == "DS_RENDERER" && main(v))));
    !asked_main
}

