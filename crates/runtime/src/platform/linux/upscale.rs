//! The vendor upscalers on Linux, in the place of the title's TAA (`Exec::taa_upscale`): each is a
//! library of its own beside the game (`upscalers/`), built or supplied apart from it and loaded
//! the first time it is asked for, all with one small C interface (`Api`; FSR 3.1's is
//! upscale_bridge.cpp). Without a library the menu does not offer its upscaler and the title's TAA
//! stays. The interface to the rest of the renderer is the Windows module's (`gpu/upscale.rs`).
//!
//! The frame's jitter, camera and cuts are read from the constants the title gives its own TAA
//! (`framegen::read_constants`), not paired with a frame by its number.
// (The Windows module's interface: some of it is never used here.)
#![allow(dead_code)]
use super::vk::ctx;
use ash::vk::{self, Handle};
use parking_lot::Mutex;
use std::ffi::{CStr, CString};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, Ordering::Relaxed};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Off = 0,
    Xess = 1,
    Dlss = 2,
    /// FSR 3.1.
    Fsr = 3,
    /// FSR 4 (AMD's machine-learned one: RDNA 4).
    Fsr4 = 4,
}

impl Kind {
    fn parse(v: &str) -> Kind {
        match v.trim() {
            "xess" => Kind::Xess,
            "dlss" => Kind::Dlss,
            "fsr" => Kind::Fsr,
            "fsr4" => Kind::Fsr4,
            _ => Kind::Off,
        }
    }
    fn from_u8(v: u8) -> Kind {
        [Kind::Off, Kind::Xess, Kind::Dlss, Kind::Fsr, Kind::Fsr4][v.min(4) as usize]
    }
    fn name(self) -> &'static str {
        ["the game's TAA", "XeSS", "DLSS", "FSR 3.1", "FSR 4"][self as usize]
    }
    /// Its library's file name.
    fn file(self) -> Option<&'static str> {
        match self {
            Kind::Fsr => Some("libregaliant_fsr.so"),
            Kind::Fsr4 => Some("libregaliant_fsr4.so"),
            Kind::Xess => Some("libregaliant_xess.so"),
            Kind::Dlss => Some("libregaliant_dlss.so"),
            Kind::Off => None,
        }
    }
    /// The maker's own file its library needs beside it (AMD's and Intel's are Windows ones:
    /// upscale_winlib.hpp).
    fn maker_file(self) -> Option<&'static str> {
        match self {
            Kind::Fsr4 => Some("amd_fidelityfx_upscaler_vk.dll"),
            Kind::Xess => Some("libxess.dll"),
            Kind::Dlss => Some("libnvidia-ngx-dlss.so.310.9.16"),
            _ => None,
        }
    }
    /// Both are there.
    fn installed(self) -> bool {
        let there = |f: &str| lib_dir().join(f).is_file();
        self.file().is_some_and(there) && self.maker_file().is_none_or(there)
    }
}

pub struct Tex {
    pub image: vk::Image,
    pub view: vk::ImageView,
    pub range: vk::ImageSubresourceRange,
    pub format: vk::Format,
    /// The image's own size (the render size may be a part of it).
    pub size: (u32, u32),
    pub usage: vk::ImageUsageFlags,
    /// Its layout while the upscaler runs.
    pub layout: vk::ImageLayout,
}

/// The inputs of one replacement: the scene colour, depth and motion vectors
/// sampled (at the render size), the output written (at the output size:
/// the same in the native anti-aliasing modes).
pub struct Inputs {
    pub color: Tex,
    pub depth: Tex,
    pub velocity: Tex,
    pub output: Tex,
    /// The render size (the inputs').
    pub in_width: u32,
    pub in_height: u32,
    /// The output size.
    pub width: u32,
    pub height: u32,
    /// The colour is tone-mapped (sRGB-encoded) rather than the HDR scene.
    pub ldr: bool,
    /// The frame's jitter, in pixels of the render size (the title's, `crate::jitter`).
    pub jitter_x: f32,
    pub jitter_y: f32,
    /// The title's frame (as on Windows).
    pub frame: Option<u64>,
    /// What the title gave its TAA for this frame.
    pub constants: super::framegen::FrameConstants,
}

/// One image as the libraries take it (its view sampled).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ImageDesc {
    image: u64,
    view: u64,
    format: u32,
    width: u32,
    height: u32,
    reserved: u32,
}

impl ImageDesc {
    fn of(t: &Tex) -> ImageDesc {
        ImageDesc { image: t.image.as_raw(), view: t.view.as_raw(), format: t.format.as_raw() as u32, width: t.size.0, height: t.size.1, reserved: 0 }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Params {
    color: ImageDesc,
    depth: ImageDesc,
    motion: ImageDesc,
    output: ImageDesc,
    jitter: [f32; 2],
    near: f32,
    far: f32,
    fov: f32,
    milliseconds: f32,
    reset: u32,
    reserved: u32,
    reprojection: [f32; 16],
}

type Create = unsafe extern "C" fn(vk::Instance, vk::PhysicalDevice, vk::Device, u32, u32, u32, u32, u32, *mut usize) -> i32;

#[derive(Clone, Copy)]
struct Api {
    create: Create,
    dispatch: unsafe extern "C" fn(usize, vk::CommandBuffer, *const Params) -> i32,
    destroy: unsafe extern "C" fn(usize),
    /// Whether it reads images of this format.
    takes: unsafe extern "C" fn(u32) -> u32,
    /// What it said since the last call (a library may have nothing to say).
    notes: Option<unsafe extern "C" fn() -> *const libc::c_char>,
    /// The Vulkan extensions it names itself (DLSS).
    extensions: Option<Extensions>,
}

/// Each gives a list of names and their number (under 0: none, the notes say why).
#[derive(Clone, Copy)]
struct Extensions {
    instance: unsafe extern "C" fn(*mut *const *const libc::c_char) -> i32,
    device: unsafe extern "C" fn(vk::Instance, vk::PhysicalDevice, *mut *const *const libc::c_char) -> i32,
}

impl Api {
    fn take_notes(&self) -> String {
        let Some(f) = self.notes else { return String::new() };
        let p = unsafe { f() };
        if p.is_null() { String::new() } else { unsafe { CStr::from_ptr(p) }.to_string_lossy().replace('\n', " ").trim().to_string() }
    }
}

const ABI: u32 = 1;
/// `create`'s answer for a view the upscaler does not take at its size: the title's TAA keeps that
/// one, and the upscaler stays for the others (DLSS).
const WRONG_SIZE: i32 = 7000;

/// Work a library gives the game's queue itself (XeSS: its data, while its context is made),
/// under the queue's lock.
unsafe extern "C" fn submit(queue: vk::Queue, n: u32, infos: *const vk::SubmitInfo<'_>, fence: vk::Fence) -> vk::Result {
    let c = ctx();
    let _held = c.queue.lock();
    unsafe { (c.device.fp_v1_0().queue_submit)(queue, n, infos, fence) }
}

/// The upscalers' folder: `DS_UPSCALER_DIR`, else `upscalers` beside the executable.
fn lib_dir() -> std::path::PathBuf {
    std::env::var_os("DS_UPSCALER_DIR").map(Into::into).unwrap_or_else(|| std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("upscalers"))).unwrap_or_default())
}

/// `k`'s library, loaded once (None: not there, or not one of this version; said in the log).
fn api(k: Kind) -> Option<Api> {
    static LIBS: [OnceLock<Option<Api>>; 5] = [const { OnceLock::new() }; 5];
    *LIBS[k as usize].get_or_init(|| {
        let path = lib_dir().join(k.file()?);
        if let Some(f) = k.maker_file()
            && !lib_dir().join(f).is_file()
        {
            crate::info!("upscaler: no {} ({f} is not in {})", k.name(), lib_dir().display());
            return None;
        }
        match unsafe { load(&path) } {
            Ok(a) => {
                crate::info!("upscaler: {} loaded ({})", k.name(), path.display());
                Some(a)
            }
            Err(e) => {
                crate::info!("upscaler: no {} ({e})", k.name());
                None
            }
        }
    })
}

unsafe fn load(path: &std::path::Path) -> Result<Api, String> {
    if !path.is_file() {
        return Err(format!("{} is not there", path.display()));
    }
    unsafe {
        let p = CString::new(path.as_os_str().as_encoded_bytes()).map_err(|e| e.to_string())?;
        // (For the process's life, as the Vulkan loader.)
        let h = libc::dlopen(p.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
        if h.is_null() {
            let e = libc::dlerror();
            return Err(if e.is_null() { "unknown loader error".into() } else { CStr::from_ptr(e).to_string_lossy().into_owned() });
        }
        let sym = |name: &CStr| {
            let p = libc::dlsym(h, name.as_ptr());
            if p.is_null() { Err(format!("{} has no {}", path.display(), name.to_string_lossy())) } else { Ok(p) }
        };
        let abi: unsafe extern "C" fn() -> u32 = std::mem::transmute(sym(c"regaliant_up_abi")?);
        if abi() != ABI {
            return Err(format!("{} is for another version of the game (interface {}, {ABI} wanted)", path.display(), abi()));
        }
        let set_submit = libc::dlsym(h, c"regaliant_up_submit".as_ptr());
        if !set_submit.is_null() {
            let set_submit: unsafe extern "C" fn(unsafe extern "C" fn(vk::Queue, u32, *const vk::SubmitInfo<'_>, vk::Fence) -> vk::Result) = std::mem::transmute(set_submit);
            set_submit(submit);
        }
        let set_folder = libc::dlsym(h, c"regaliant_up_data_dir".as_ptr());
        if !set_folder.is_null() {
            let folder = crate::paths().cache.join("ngx");
            let _ = std::fs::create_dir_all(&folder);
            let folder = CString::new(folder.as_os_str().as_encoded_bytes()).map_err(|e| e.to_string())?;
            let set_folder: unsafe extern "C" fn(*const libc::c_char) = std::mem::transmute(set_folder);
            set_folder(folder.as_ptr());
        }
        let (instance, device) = (libc::dlsym(h, c"regaliant_up_instance_extensions".as_ptr()), libc::dlsym(h, c"regaliant_up_device_extensions".as_ptr()));
        Ok(Api {
            create: std::mem::transmute::<*mut libc::c_void, Create>(sym(c"regaliant_up_create")?),
            dispatch: std::mem::transmute(sym(c"regaliant_up_dispatch")?),
            destroy: std::mem::transmute(sym(c"regaliant_up_destroy")?),
            takes: std::mem::transmute(sym(c"regaliant_up_takes")?),
            notes: {
                let p = libc::dlsym(h, c"regaliant_up_notes".as_ptr());
                (!p.is_null()).then(|| std::mem::transmute(p))
            },
            extensions: (!instance.is_null() && !device.is_null()).then(|| Extensions { instance: std::mem::transmute(instance), device: std::mem::transmute(device) }),
        })
    }
}

/// The upscaler chosen now: the PC tab's Anti-Aliasing (`DS_UPSCALER` at the start).
static CHOICE: AtomicU8 = AtomicU8::new(u8::MAX);
/// The next evaluation starts a new history (another upscaler chosen).
static SWITCHED: AtomicBool = AtomicBool::new(false);
static PINNED_TAA: OnceLock<&'static str> = OnceLock::new();
static FAILED: [AtomicBool; 5] = [const { AtomicBool::new(false) }; 5];
/// The device has what the upscalers' shaders need (`apply_sdk_features`).
static DEVICE_OK: AtomicBool = AtomicBool::new(false);
/// And what FSR 4's networks need: matrices of 8-bit floats (`SdkFeatures`).
static MATRICES_OK: AtomicBool = AtomicBool::new(false);
/// And XeSS: descriptors of any type, whole-number dot products (`SdkFeatures`).
static XESS_OK: AtomicBool = AtomicBool::new(false);
/// And DLSS: an NVIDIA card it runs on, with the extensions it names (`dlss`).
static DLSS_OK: AtomicBool = AtomicBool::new(false);
/// The view an upscaler last refused for its size (`WRONG_SIZE`).
static REFUSED: Mutex<Option<(Kind, Key)>> = Mutex::new(None);
/// The last evaluation recorded (at replay) succeeded: only then is its output shown.
static EVAL_OK: AtomicBool = AtomicBool::new(false);
static MIP_BIAS16: AtomicI32 = AtomicI32::new(0);

pub fn choice() -> Kind {
    // (The native renderer's own upscalers are Windows libraries: the title's TAA with it here.)
    if crate::native_rt::own() {
        return Kind::Off;
    }
    match CHOICE.load(Relaxed) {
        u8::MAX => {
            let k = Kind::parse(&std::env::var("DS_UPSCALER").unwrap_or_default());
            let _ = CHOICE.compare_exchange(u8::MAX, k as u8, Relaxed, Relaxed);
            Kind::from_u8(CHOICE.load(Relaxed))
        }
        v => Kind::from_u8(v),
    }
}

/// A new choice from the settings, from the next frame on. The title's TAA runs while its
/// library or the device cannot run it (`active`).
pub fn set_choice(v: &str) {
    let k = Kind::parse(v);
    if PINNED_TAA.get().is_some() || CHOICE.swap(k as u8, Relaxed) == k as u8 {
        return;
    }
    SWITCHED.store(true, Relaxed);
    // (The settings are first applied before the device is made.)
    crate::info!("upscaler: {} chosen{}", k.name(), if k == Kind::Off || !DEVICE_OK.load(Relaxed) || ready(k) { "" } else { " (not available here: the game's TAA stays)" });
}

/// The title's TAA for the whole run (`why`).
pub fn pin_taa(why: &'static str) {
    let _ = PINNED_TAA.set(why);
    CHOICE.store(Kind::Off as u8, Relaxed);
}

fn ready(k: Kind) -> bool {
    let device = match k {
        Kind::Off => false,
        Kind::Fsr4 => DEVICE_OK.load(Relaxed) && MATRICES_OK.load(Relaxed),
        Kind::Xess => DEVICE_OK.load(Relaxed) && XESS_OK.load(Relaxed),
        Kind::Dlss => DEVICE_OK.load(Relaxed) && DLSS_OK.load(Relaxed),
        Kind::Fsr => DEVICE_OK.load(Relaxed),
    };
    device && !FAILED[k as usize].load(Relaxed) && api(k).is_some()
}

pub fn active() -> bool {
    ready(choice())
}

pub fn last_eval_ok() -> bool {
    EVAL_OK.load(Relaxed)
}

/// Whether the menu offers `name`.
pub fn offered(name: &str) -> bool {
    !crate::native_rt::own() && ready(Kind::parse(name))
}

pub fn choices() -> Vec<(String, String)> {
    let mut v = vec![("off".to_string(), "TAA (the game's)".to_string())];
    v.extend([("dlss", "DLSS"), ("fsr4", "FSR 4"), ("fsr", "FSR 3.1"), ("xess", "XeSS")].iter().filter(|(n, _)| offered(n)).map(|(n, l)| (n.to_string(), l.to_string())));
    v
}

/// `k` stops for the session: the title's TAA from now on, the player told once in the HUD.
fn fail(k: Kind, why: impl std::fmt::Display) {
    if !FAILED[k as usize].swap(true, Relaxed) {
        crate::warn!("upscaler: {} stopped for this session, the game's TAA from now on: {why}", k.name());
        let note = match k {
            Kind::Dlss => "PC_NOTE_DLSS",
            Kind::Xess => "PC_NOTE_XESS",
            _ => "PC_NOTE_FSR",
        };
        crate::pcsettings::popup::note(note, "PC_NOTE_TAA");
    }
}

pub fn mip_bias() -> f32 {
    MIP_BIAS16.load(Relaxed) as f32 / 16.0
}

/// The title's surface textures' added level-of-detail bias while an upscaler runs, in 1/16 steps.
pub fn mip_bias16() -> i32 {
    MIP_BIAS16.load(Relaxed)
}

/// Each vblank, the sizes in effect: the textures' bias and the camera's jitter follow them.
pub fn note_sizes(render: (u32, u32), out: (u32, u32)) {
    if crate::native_rt::own() {
        return;
    }
    let ratio = out.0 as f32 / render.0.max(1) as f32;
    let on = active() && render.1 > 0 && ratio >= 1.0;
    // (The upscalers' guides: log2 of the render size over the output's, less one for FSR and
    // DLSS, so that surfaces keep the detail the output shows.)
    let less = if choice() == Kind::Xess { 0.0 } else { 1.0 };
    let bias = if on { ((-ratio.log2() - less) * 16.0).round() as i32 } else { 0 };
    if MIP_BIAS16.swap(bias, Relaxed) != bias {
        crate::info!("upscaler: texture bias {:+.2} for {}x{} to {}x{}", bias as f32 / 16.0, render.0, render.1, out.0, out.1);
    }
    // (The title's own jitter covers half a pixel in 8 phases. The upscalers need the whole pixel,
    // in 8 phases times the output's pixels for each rendered one.)
    crate::jitter::set_upscaler_jitter(on.then(|| (((8.0 * ratio * ratio) as u32).max(8), 2.0)));
}

/// The render size, the output's, and whether the camera's far plane is infinite.
type Key = (u32, u32, u32, u32, bool);

/// An upscaler made for one pair of sizes.
struct Context {
    kind: Kind,
    key: Key,
    handle: usize,
    frames: u64,
    last: std::time::Instant,
    used_flip: u64,
}

/// A context no longer used: freed once the GPU work recorded with it completed (`seq`: the batch
/// sequence that work came before, taken `RETIRE_FLIPS` after it was put aside, as
/// `upmerge::Retired`).
struct Retired {
    kind: Kind,
    handle: usize,
    flip: u64,
    seq: Option<u64>,
}

const RETIRE_FLIPS: u64 = 8;
static CONTEXT: Mutex<Option<Context>> = Mutex::new(None);
static RETIRED: Mutex<Vec<Retired>> = Mutex::new(Vec::new());

fn retire(c: Context) {
    RETIRED.lock().push(Retired { kind: c.kind, handle: c.handle, flip: super::FRAMES.load(Relaxed), seq: None });
}

/// At each flip: the contexts put aside are freed once nothing uses them, and the one left by a
/// choice of the title's TAA is put aside.
pub fn free_retired() {
    let now = super::FRAMES.load(Relaxed);
    let chosen = choice();
    if let Some(mut g) = CONTEXT.try_lock() {
        if g.as_ref().is_some_and(|c| c.kind != chosen && c.used_flip + RETIRE_FLIPS <= now) {
            if let Some(c) = g.take() {
                retire(c);
            }
        }
    }
    let mut r = RETIRED.lock();
    if r.is_empty() {
        return;
    }
    let done = super::exec::completed_seq();
    r.retain_mut(|x| {
        if x.seq.is_none() && now >= x.flip + RETIRE_FLIPS {
            x.seq = Some(super::exec::next_seq());
        }
        let free = x.seq.is_some_and(|s| done >= s);
        if free {
            if let Some(a) = api(x.kind) {
                unsafe { (a.destroy)(x.handle) };
                crate::info!("upscaler: {}'s images of an earlier size or choice freed", x.kind.name());
            }
        }
        !free
    });
}

/// Records the chosen upscaler into `cmd` after the title's TAA (every image in GENERAL layout).
/// False: it cannot run, and the title's TAA result stays.
pub fn record(cmd: vk::CommandBuffer, inp: &Inputs) -> bool {
    let k = choice();
    if !ready(k) {
        return false;
    }
    let Some(a) = api(k) else { return false };
    // (The vectors and depth are read by the colour's pixels.)
    let render = (inp.in_width, inp.in_height);
    if [&inp.color, &inp.depth, &inp.velocity].iter().any(|t| t.size != render) {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| crate::warn!("upscaler: the TAA's images have other sizes than its {}x{}: colour {:?}, depth {:?}, motion {:?} (the title's TAA runs)", render.0, render.1, inp.color.size, inp.depth.size, inp.velocity.size));
        return false;
    }
    if let Some(t) = [&inp.color, &inp.output].iter().find(|t| unsafe { (a.takes)(t.format.as_raw() as u32) } == 0) {
        fail(k, format_args!("it does not read {:?}", t.format));
        return false;
    }
    let cam = &inp.constants;
    let key = (render.0, render.1, inp.width, inp.height, cam.infinite);
    if *REFUSED.lock() == Some((k, key)) {
        return false;
    }
    let mut g = CONTEXT.lock();
    if g.as_ref().is_some_and(|c| c.kind != k || c.key != key) {
        if let Some(old) = g.take() {
            retire(old);
        }
    }
    if g.is_none() {
        let c = ctx();
        let t = std::time::Instant::now();
        let mut handle = 0usize;
        let mut make = || unsafe { (a.create)(c.instance.handle(), c.pdev, c.device.handle(), key.0, key.1, key.2, key.3, u32::from(cam.infinite), &mut handle) };
        let r = if k == Kind::Dlss {
            let _call = dlss::call();
            crate::mem::with_cuda_window("DLSS's start", make)
        } else {
            make()
        };
        if r == WRONG_SIZE {
            crate::info!("upscaler: {} does not take {}x{} for {}x{}, the game's TAA for this view: {}", k.name(), key.0, key.1, key.2, key.3, a.take_notes());
            *REFUSED.lock() = Some((k, key));
            return false;
        }
        if r != 0 || handle == 0 {
            drop(g);
            fail(k, format_args!("it could not be made for {}x{} to {}x{} (code {r}) {}", key.0, key.1, key.2, key.3, a.take_notes()));
            return false;
        }
        crate::info!("upscaler: {} {}x{} to {}x{}, made in {} ms; camera near {}, far {}, vertical field of view {:.1} degrees", k.name(), key.0, key.1, key.2, key.3, t.elapsed().as_millis(), cam.near, cam.far, cam.fov.to_degrees());
        let said = a.take_notes();
        if !said.is_empty() {
            crate::info!("upscaler: {} said: {said}", k.name());
        }
        *g = Some(Context { kind: k, key, handle, frames: 0, last: std::time::Instant::now(), used_flip: 0 });
    }
    let Some(c) = g.as_mut() else { return false };
    let now = std::time::Instant::now();
    let flip = super::FRAMES.load(Relaxed);
    let switched = SWITCHED.swap(false, Relaxed);
    // (The title drops its own history at a cut; a gap in the frames is one for the upscaler.)
    let reset = switched || c.frames == 0 || !cam.history || flip > c.used_flip + 4;
    let milliseconds = if c.frames == 0 { 16.7 } else { (now - c.last).as_secs_f32() * 1000.0 };
    (c.last, c.used_flip, c.frames) = (now, flip, c.frames + 1);
    let params = Params {
        color: ImageDesc::of(&inp.color),
        depth: ImageDesc::of(&inp.depth),
        motion: ImageDesc::of(&inp.velocity),
        output: ImageDesc::of(&inp.output),
        jitter: cam.jitter,
        near: cam.near,
        far: cam.far,
        fov: cam.fov,
        milliseconds: milliseconds.clamp(1.0, 100.0),
        reset: u32::from(reset),
        reserved: 0,
        reprojection: cam.reprojection,
    };
    let (handle, frame) = (c.handle, c.frames);
    drop(g);
    super::vk::defer::external(cmd, Box::new(move |cb| {
        times::before(cb);
        let run = || unsafe { (a.dispatch)(handle, cb, &params) };
        let r = if k == Kind::Dlss && frame <= dlss::FRAMES_ON_TRIAL {
            // (Its networks are made in the first one.)
            let call = dlss::call();
            let r = if frame == 1 { crate::mem::with_cuda_window("DLSS's first frame", run) } else { run() };
            drop(call);
            if r == 0 && frame == dlss::FRAMES_ON_TRIAL {
                dlss::settled();
            }
            r
        } else {
            run()
        };
        times::after(cb);
        EVAL_OK.store(r == 0, Relaxed);
        if r != 0 {
            fail(k, format_args!("its dispatch failed ({r}) {}", a.take_notes()));
        }
    }));
    true
}

/// `DS_UPSCALE_TIMES=1`: the upscaler's GPU time, its mean logged every 300 frames.
mod times {
    use super::*;
    const RING: u32 = 16;
    static POOL: OnceLock<Option<vk::QueryPool>> = OnceLock::new();
    static N: AtomicU32 = AtomicU32::new(0);
    static SUM: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
    fn pool() -> Option<vk::QueryPool> {
        *POOL.get_or_init(|| {
            if std::env::var("DS_UPSCALE_TIMES").ok().as_deref() != Some("1") {
                return None;
            }
            unsafe { ctx().device.create_query_pool(&vk::QueryPoolCreateInfo::default().query_type(vk::QueryType::TIMESTAMP).query_count(RING * 2), None) }.ok()
        })
    }
    pub fn before(cb: vk::CommandBuffer) {
        let Some(p) = pool() else { return };
        let d = &ctx().device;
        let n = N.load(Relaxed);
        let at = n % RING * 2;
        unsafe {
            let mut t = [0u64; 2];
            if n >= RING && d.get_query_pool_results(p, at, &mut t, vk::QueryResultFlags::TYPE_64).is_ok() && t[1] > t[0] {
                SUM[0].fetch_add(t[1] - t[0], Relaxed);
                if SUM[1].fetch_add(1, Relaxed) == 299 {
                    let period = ctx().instance.get_physical_device_properties(ctx().pdev).limits.timestamp_period as f64;
                    crate::info!("upscaler: {:.3} ms of GPU time a frame (300 frames)", SUM[0].swap(0, Relaxed) as f64 / 300.0 * period / 1e6);
                    SUM[1].store(0, Relaxed);
                }
            }
            d.cmd_reset_query_pool(cb, p, at, 2);
            d.cmd_write_timestamp(cb, vk::PipelineStageFlags::ALL_COMMANDS, p, at);
        }
    }
    pub fn after(cb: vk::CommandBuffer) {
        let Some(p) = pool() else { return };
        unsafe { ctx().device.cmd_write_timestamp(cb, vk::PipelineStageFlags::ALL_COMMANDS, p, N.fetch_add(1, Relaxed) % RING * 2 + 1) };
    }
}

#[derive(Default)]
pub struct DeviceNeeds { pub extensions: Vec<CString>, pub mutable_descriptor: bool, pub features: Vec<String>, pub sl_graphics_queues: u32, pub sl_compute_queues: u32 }
pub fn render_scale() -> f32 { 1.0 }
/// A Windows file's version resource (the native renderer's log line): none read on Linux.
pub fn file_version(_path: &std::path::Path) -> Option<String> { None }
pub fn instance_extensions(avail: &[vk::ExtensionProperties]) -> Vec<CString> { dlss::instance_extensions(avail) }
pub fn device_needs(_instance: &ash::Instance, _pdev: vk::PhysicalDevice) -> DeviceNeeds { DeviceNeeds::default() }
pub fn apply_features(_f10: &mut vk::PhysicalDeviceFeatures, _f11: &mut vk::PhysicalDeviceVulkan11Features<'_>, _f12: &mut vk::PhysicalDeviceVulkan12Features<'_>, _f13: &mut vk::PhysicalDeviceVulkan13Features<'_>, _n: &DeviceNeeds) {}
/// The features only the upscalers' own shaders use, turned on after the pipeline store's
/// identity is made (`vk::init`): no pipeline of the title's depends on them, and stored ones stay
/// valid.
#[derive(Default)]
pub struct SdkFeatures {
    matrices: vk::PhysicalDeviceCooperativeMatrixFeaturesKHR<'static>,
    float8: Float8Features,
    descriptors: vk::PhysicalDeviceMutableDescriptorTypeFeaturesEXT<'static>,
    fsr4: bool,
    xess: bool,
}

/// `VkPhysicalDeviceShaderFloat8FeaturesEXT` (VK_EXT_shader_float8: not in ash yet).
#[repr(C)]
struct Float8Features {
    s_type: vk::StructureType,
    p_next: *mut libc::c_void,
    float8: vk::Bool32,
    matrices: vk::Bool32,
}

impl Default for Float8Features {
    fn default() -> Self {
        Float8Features { s_type: vk::StructureType::from_raw(1000567000), p_next: std::ptr::null_mut(), float8: 0, matrices: 0 }
    }
}

const FLOAT8: &CStr = c"VK_EXT_shader_float8";

impl SdkFeatures {
    /// The core ones into the device's own lists.
    pub fn apply(
        &mut self,
        instance: &ash::Instance,
        pdev: vk::PhysicalDevice,
        f10: &mut vk::PhysicalDeviceFeatures,
        f11: &mut vk::PhysicalDeviceVulkan11Features<'_>,
        f12: &mut vk::PhysicalDeviceVulkan12Features<'_>,
        f13: &mut vk::PhysicalDeviceVulkan13Features<'_>,
        extensions: &mut Vec<*const libc::c_char>,
    ) {
        let (mut s11, mut s12, mut s13) = (vk::PhysicalDeviceVulkan11Features::default(), vk::PhysicalDeviceVulkan12Features::default(), vk::PhysicalDeviceVulkan13Features::default());
        let has = |name: &CStr| unsafe { instance.enumerate_device_extension_properties(pdev) }.unwrap_or_default().iter().any(|e| e.extension_name_as_c_str().is_ok_and(|n| n == name));
        let matrix_extensions = Kind::Fsr4.installed() && has(ash::khr::cooperative_matrix::NAME) && has(FLOAT8);
        let s10 = {
            let mut f = vk::PhysicalDeviceFeatures2::default().push_next(&mut s11).push_next(&mut s12).push_next(&mut s13);
            if matrix_extensions {
                f = f.push_next(&mut self.matrices);
                self.float8.p_next = f.p_next;
                f.p_next = (&raw mut self.float8).cast();
            }
            unsafe { instance.get_physical_device_features2(pdev, &mut f) };
            f.features
        };
        (self.matrices.p_next, self.float8.p_next) = (std::ptr::null_mut(), std::ptr::null_mut());
        f10.shader_int16 = s10.shader_int16;
        // (The SDK's shaders write R16, RG16 and RGBA16 images.)
        DEVICE_OK.store(f10.shader_storage_image_extended_formats != 0, Relaxed);
        // FSR 4's networks: matrices of 8-bit floats, with Vulkan's memory model, variable
        // pointers, 16-bit storage and whole subgroups of a set size.
        self.fsr4 = matrix_extensions
            && [self.matrices.cooperative_matrix, self.float8.float8, self.float8.matrices, s10.shader_int16, s11.storage_buffer16_bit_access, s11.variable_pointers, s12.vulkan_memory_model, s12.shader_int8, s13.subgroup_size_control]
                .iter()
                .all(|&v| v != 0);
        if self.fsr4 {
            f11.storage_buffer16_bit_access = 1;
            (f11.variable_pointers, f11.variable_pointers_storage_buffer) = (1, s11.variable_pointers_storage_buffer);
            (f12.vulkan_memory_model, f12.vulkan_memory_model_device_scope) = (1, s12.vulkan_memory_model_device_scope);
            (f13.subgroup_size_control, f13.compute_full_subgroups) = (1, s13.compute_full_subgroups);
            self.matrices.cooperative_matrix_robust_buffer_access = 0;
            extensions.extend([ash::khr::cooperative_matrix::NAME.as_ptr(), FLOAT8.as_ptr()]);
        } else if Kind::Fsr4.installed() {
            crate::info!("upscaler: no FSR 4: the card or its driver has no matrices of 8-bit floats (AMD RX 9000 cards have them)");
        }
        MATRICES_OK.store(self.fsr4, Relaxed);
        // (What its own query of the device's needs names, the first two on for the title too.)
        self.xess = Kind::Xess.installed()
            && has(ash::ext::mutable_descriptor_type::NAME)
            && [f12.shader_int8, f12.scalar_block_layout, f10.shader_storage_image_write_without_format, s13.shader_integer_dot_product].iter().all(|&v| v != 0);
        if self.xess {
            f13.shader_integer_dot_product = 1;
            self.descriptors.mutable_descriptor_type = 1;
            extensions.push(ash::ext::mutable_descriptor_type::NAME.as_ptr());
        } else if Kind::Xess.installed() {
            crate::info!("upscaler: no XeSS: the card or its driver lacks a feature it needs");
        }
        XESS_OK.store(self.xess, Relaxed);
        if let Some(wanted) = dlss::device_extensions(instance, pdev) {
            // (The old extension of buffer addresses may not be on with Vulkan 1.2's feature of
            // the same, which the title's renderer uses.)
            let wanted: Vec<_> = wanted.into_iter().filter(|&w| w != ash::ext::buffer_device_address::NAME || f12.buffer_device_address == 0).collect();
            if let Some(w) = wanted.iter().find(|w| !has(w)) {
                crate::info!("upscaler: no DLSS: the driver has no {}", w.to_string_lossy());
            } else {
                crate::info!("upscaler: DLSS's device extensions: {}", wanted.iter().map(|w| w.to_string_lossy()).collect::<Vec<_>>().join(", "));
                for w in wanted {
                    if !extensions.iter().any(|&p| unsafe { CStr::from_ptr(p) } == w) {
                        extensions.push(w.as_ptr());
                    }
                }
                DLSS_OK.store(true, Relaxed);
            }
        }
    }

    /// Its own structures at the head of `next`, the device description's list.
    pub fn link(&mut self, next: *const libc::c_void) -> *const libc::c_void {
        let mut next = next;
        if self.xess {
            self.descriptors.p_next = next.cast_mut();
            next = (&raw const self.descriptors).cast();
        }
        if self.fsr4 {
            self.matrices.p_next = next.cast_mut();
            self.float8.p_next = (&raw mut self.matrices).cast();
            next = (&raw const self.float8).cast();
        }
        next
    }
}
#[path = "upscale_dlss.rs"]
mod dlss;

/// The device was made (`device_call`).
pub fn device_created(_instance: &ash::Instance, _pdev: vk::PhysicalDevice, _device: &ash::Device, _qf: u32, _queues: u32) {
    if DLSS_OK.load(Relaxed) {
        dlss::end();
    }
}
pub fn present_hook() -> Option<vk::PFN_vkQueuePresentKHR> { None }
pub fn note_sl_present() {}
pub fn set_jitter_scale(_x: f32, _y: f32) {}

#[path = "../../gpu/upscale_view.rs"]
mod view;
pub use view::{main_view, SMALL_VIEWS};

// Streamline (DLSS upscaling and DLSS frame generation, `gpu::upscale` and
// `gpu::upscale::framegen` on Windows) is not loaded on Linux: these are the same entry points,
// answering "not loaded / off", so the shared code runs unchanged. DLSS's upscaling runs here
// through NVIDIA's own Linux library (`dlss`), and Linux's frame generation is FSR3's
// (`gpu::framegen`, platform/linux/framegen.rs).

/// A helper process (shader preparation, checks): loads no Streamline (as on Windows).
pub static HELPER: AtomicBool = AtomicBool::new(false);
/// vkCreateDevice with DLSS's extensions is one of its calls on trial: until `device_created`, so a
/// device refused because of them counts too.
pub fn device_call() -> impl Drop {
    if DLSS_OK.load(Relaxed) {
        dlss::begin();
    }
    Nothing
}
pub fn sl_present_call() -> impl Drop { Nothing }
pub struct Nothing;
impl Drop for Nothing { fn drop(&mut self) {} }
pub fn frame_generation_queues(_graphics: u32, _compute: u32) {}
pub fn frame_generation_queues_missing(_have: u32, _want: u32) {}
pub fn streamline_loaded() -> bool { false }
pub fn streamline_settled(_why: &str) {}
pub fn streamline_trial_end() {}

/// DLSS frame generation through Streamline: off on Linux (see above).
pub mod framegen {
    use super::Tex;
    use ash::vk;

    /// Streamline's swapchain functions (as on Windows; never given on Linux).
    #[derive(Clone, Copy)]
    pub struct SwapFns {
        pub create: vk::PFN_vkCreateSwapchainKHR,
        pub destroy: vk::PFN_vkDestroySwapchainKHR,
        pub images: vk::PFN_vkGetSwapchainImagesKHR,
        pub acquire: vk::PFN_vkAcquireNextImageKHR,
        pub destroy_surface: vk::PFN_vkDestroySurfaceKHR,
    }
    pub fn active() -> bool { false }
    pub fn enabled() -> bool { false }
    pub fn ready() -> bool { false }
    pub fn wants_proxy() -> bool { false }
    pub fn swap_fns() -> Option<SwapFns> { None }
    pub fn leave_out(_why: &str) {}
    pub fn note_proxied(_on: bool) {}
    pub fn note_camera(_frame: u64, _vc: u64) {}
    pub fn set_player_choice(_n: u32) {}
    pub fn set_test_choice(_n: u32) {}
    pub fn scene(_cmd: vk::CommandBuffer, _frame: u64, _depth: Tex, _mvec: Tex, _extent: (u32, u32), _jitter: (f32, f32)) {}
    pub fn scene_frame() -> Option<u64> { None }
    pub fn frame_of(_buffer: u64) -> Option<u64> { None }
    pub fn output(_buffer: u64) {}
    pub fn swapchain_changing() {}
    pub fn present_begin(_buffer: Option<u64>) -> Option<u64> { None }
    pub fn present_end(_frame: Option<u64>) {}
    pub fn present_ui(_cmd: vk::CommandBuffer, _frame: u64, _bw: u32, _bh: u32, _format: vk::Format, _rect: (u32, u32, u32, u32), _ui: &[(u32, u32, u32, u32)]) -> bool { false }
    pub fn shot(_name: &str) {}
    /// The output pass's targets (never made on Linux).
    pub struct OutputTargets {
        pub hudless_image: vk::Image,
        pub hudless_view: vk::ImageView,
        pub empty_view: vk::ImageView,
    }
    pub fn output_targets(_cmd: vk::CommandBuffer, _frame: u64, _format: vk::Format, _w: u32, _h: u32) -> Option<OutputTargets> { None }
    pub fn capture_alpha(_cmd: vk::CommandBuffer, _t: &OutputTargets, _layer: vk::ImageView, _layout: vk::ImageLayout) {}
    pub fn finish_shot(_fence: vk::Fence) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_libraries_interface() {
        assert_eq!(std::mem::size_of::<ImageDesc>(), 32);
        assert_eq!(std::mem::size_of::<Params>(), 224);
        assert_eq!(std::mem::offset_of!(Params, jitter), 128);
        assert_eq!(std::mem::offset_of!(Params, reprojection), 160);
    }

    #[test]
    fn choices_parse() {
        for k in [Kind::Off, Kind::Xess, Kind::Dlss, Kind::Fsr, Kind::Fsr4] {
            assert_eq!(Kind::from_u8(k as u8), k);
        }
        assert_eq!(Kind::parse(" fsr "), Kind::Fsr);
        assert_eq!(Kind::parse("taa"), Kind::Off);
    }
}
