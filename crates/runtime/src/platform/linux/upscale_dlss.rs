//! NVIDIA DLSS among the Linux upscalers (`super`): what it needs beyond the others. Its library
//! (upscale_dlss_bridge.cpp) is built only by someone who accepts NVIDIA's licence, with NVIDIA's
//! files from NVIDIA; nothing here loads it without NVIDIA's own driver.
//!
//! Not yet run on an NVIDIA card: written on a PC with an AMD one. So a start that ends inside one
//! of DLSS's calls is counted (`Trial`), and after two in a row the game starts without it.
use super::{Extensions, Kind, api, lib_dir};
use ash::vk;
use parking_lot::Mutex;
use std::ffi::{CStr, CString};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// DLSS's first frames, on trial whenever they come: its networks are made in them.
pub const FRAMES_ON_TRIAL: u64 = 3;
/// Starts in a row that ended inside one of DLSS's calls before it is left out.
const DEATHS: u32 = 2;

/// Its files are there, with NVIDIA's driver, in the game itself (not in the shader preparation's
/// own processes), and it has not ended the last starts.
pub fn usable() -> bool {
    static USABLE: OnceLock<bool> = OnceLock::new();
    *USABLE.get_or_init(|| {
        if !Kind::Dlss.installed() {
            return false;
        }
        let Ok(driver) = std::fs::read_to_string("/proc/driver/nvidia/version") else {
            crate::info!("upscaler: no DLSS: it needs an NVIDIA RTX card and NVIDIA's own driver");
            return false;
        };
        if std::env::args_os().any(|a| ["--prepare-play", "--prepare-shaders", "--prepare-chunk", "--precompile-all", "--pb-check", "--native-prepare"].iter().any(|h| a == *h)) {
            return false;
        }
        let trial = Trial::new(crate::paths().cache.join("dlss-starts.txt"), files_line(&lib_dir(), &driver));
        if trial.before >= DEATHS {
            crate::warn!("upscaler: DLSS is left out: the last {} starts with it ended inside it (it is tried again with other files or another driver, or after deleting {})", trial.before, trial.file.display());
            return false;
        }
        *TRIAL.lock() = Some(trial);
        true
    })
}

/// What the count of ended starts is for: these files, this driver, this version of the game.
fn files_line(dir: &Path, driver: &str) -> String {
    let file = |f: Option<&'static str>| {
        let m = f.and_then(|f| std::fs::metadata(dir.join(f)).ok());
        let changed = m.as_ref().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
        format!("{}+{changed}", m.map_or(0, |m| m.len()))
    };
    format!("{} {} {} {}", env!("REGALIANT_VERSION"), file(Kind::Dlss.file()), file(Kind::Dlss.maker_file()), driver.lines().next().unwrap_or("").trim())
}

/// DLSS's calls on trial: while one runs, the count in `file` holds this start too, so one that
/// ends inside it is counted by the next.
struct Trial {
    file: PathBuf,
    line: String,
    /// The starts in a row that ended in one before this start.
    before: u32,
    /// Calls running now.
    running: u32,
}

static TRIAL: Mutex<Option<Trial>> = Mutex::new(None);

impl Trial {
    fn new(file: PathBuf, line: String) -> Trial {
        let before = std::fs::read_to_string(&file).ok().and_then(|t| t.trim().split_once(' ').filter(|(_, l)| *l == line).and_then(|(n, _)| n.parse().ok())).unwrap_or(0);
        Trial { file, line, before, running: 0 }
    }
    fn write(&self, n: u32) {
        if n == 0 {
            let _ = std::fs::remove_file(&self.file);
        } else {
            if let Some(d) = self.file.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            let _ = std::fs::write(&self.file, format!("{n} {}", self.line));
        }
    }
    fn begin(&mut self) {
        if self.running == 0 {
            self.write(self.before + 1);
        }
        self.running += 1;
    }
    fn end(&mut self) {
        if self.running == 1 {
            self.write(self.before);
        }
        self.running = self.running.saturating_sub(1);
    }
}

/// One of DLSS's calls (until it is dropped).
pub struct Call;
pub fn call() -> Call {
    begin();
    Call
}
impl Drop for Call {
    fn drop(&mut self) {
        end();
    }
}
pub fn begin() {
    if let Some(t) = TRIAL.lock().as_mut() {
        t.begin();
    }
}
pub fn end() {
    if let Some(t) = TRIAL.lock().as_mut() {
        t.end();
    }
}
/// Its first frames went through: no more trial, and the count goes.
pub fn settled() {
    if let Some(t) = TRIAL.lock().take() {
        t.write(0);
        crate::info!("upscaler: DLSS's start went through");
    }
}

fn names(n: i32, list: *const *const libc::c_char) -> Option<Vec<&'static CStr>> {
    // (The library keeps them for the process's life, and it is never unloaded.)
    (n >= 0).then(|| (0..n as usize).map(|i| unsafe { CStr::from_ptr(*list.add(i)) }).collect())
}

fn extensions() -> Option<Extensions> {
    if !usable() {
        return None;
    }
    let _call = call();
    api(Kind::Dlss)?.extensions
}

fn said() -> String {
    api(Kind::Dlss).map(|a| a.take_notes()).unwrap_or_default()
}

/// The instance extensions it asks for, of those there are.
pub fn instance_extensions(available: &[vk::ExtensionProperties]) -> Vec<CString> {
    let Some(x) = extensions() else { return Vec::new() };
    let mut list = std::ptr::null();
    let n = {
        let _call = call();
        unsafe { (x.instance)(&mut list) }
    };
    let Some(wanted) = names(n, list) else {
        crate::info!("upscaler: DLSS named no instance extensions: {}", said());
        return Vec::new();
    };
    wanted.into_iter().filter(|w| available.iter().any(|e| e.extension_name_as_c_str().is_ok_and(|n| n == *w))).map(CString::from).collect()
}

/// The device extensions it asks for on this card (None: it does not run here, said in the log).
pub fn device_extensions(instance: &ash::Instance, pdev: vk::PhysicalDevice) -> Option<Vec<&'static CStr>> {
    const NVIDIA: u32 = 0x10de;
    let x = extensions()?;
    if unsafe { instance.get_physical_device_properties(pdev) }.vendor_id != NVIDIA {
        crate::info!("upscaler: no DLSS: the game runs on a card that is not NVIDIA's");
        return None;
    }
    let mut list = std::ptr::null();
    let n = {
        let _call = call();
        unsafe { (x.device)(instance.handle(), pdev, &mut list) }
    };
    let wanted = names(n, list);
    if wanted.is_none() {
        crate::info!("upscaler: no DLSS: {}", said());
    }
    wanted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_that_end_in_dlss_are_counted() {
        let dir = std::env::temp_dir().join(format!("regaliant-dlss-trial-{}", std::process::id()));
        let file = dir.join("dlss-starts.txt");
        let start = |line: &str| Trial::new(file.clone(), line.to_string());
        // A start whose calls all return leaves nothing.
        let mut t = start("a driver 1");
        t.begin();
        t.begin();
        t.end();
        assert!(file.exists());
        t.end();
        assert!(!file.exists());
        // Two that end inside one, the second after a call that returned.
        start("a driver 1").begin();
        let mut t = start("a driver 1");
        assert_eq!(t.before, 1);
        t.begin();
        t.end();
        assert_eq!(start("a driver 1").before, 1);
        t.begin();
        assert_eq!(start("a driver 1").before, DEATHS);
        // Other files or another driver count anew.
        assert_eq!(start("a driver 2").before, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
