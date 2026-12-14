//! Diagnosis (`DS_FRAME_PATH=1`): each frame's path through four points, timed, to say what a
//! long frame waited on. The hitch notes list the work that overlapped a long frame, not what
//! held it (removing a measured 8-11 ms render-thread wait shortened no frame, 2026-12-12), and
//! long frames on route1 keep the GPU busy only ~20% of their time.
//!
//! Events, each the k-th of its kind (they pair one for one up to a constant offset):
//! - `step`: the title's main loop finished a frame step (`gamestep::after_step`);
//! - `submit`: its render thread handed a frame with its flip over (CRenderContext::SubmitAndFlip);
//! - `cpflip`: our graphics command processor reached that frame's flip packet;
//! - `shown`: the vblank thread showed a flip.
//!
//! Written to `frame-path.txt` in the run directory, `<kind> <k> <ns>` a line (monotonic clock).
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

pub fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("DS_FRAME_PATH").as_deref() == Ok("1"))
}

#[derive(Clone, Copy)]
pub enum Kind { Step, Submit, CpFlip, Shown }

static COUNTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static OUT: parking_lot::Mutex<Option<std::io::BufWriter<std::fs::File>>> = parking_lot::const_mutex(None);

/// The clock of `frame-path.txt` (monotonic ns).
pub fn now() -> u64 { now_ns() }

fn now_ns() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

/// Notes one event (cheap when off).
pub fn note(kind: Kind) {
    if !on() {
        return;
    }
    note_thread(kind);
    let t = now_ns();
    let k = COUNTS[kind as usize].fetch_add(1, Relaxed) + 1;
    let name = match kind { Kind::Step => "step", Kind::Submit => "submit", Kind::CpFlip => "cpflip", Kind::Shown => "shown" };
    let mut g = OUT.lock();
    if g.is_none() {
        let Some(dir) = crate::run_dir() else { return };
        let Ok(f) = std::fs::File::create(dir.join("frame-path.txt")) else { return };
        *g = Some(std::io::BufWriter::with_capacity(1 << 16, f));
    }
    if let Some(w) = g.as_mut() {
        let _ = writeln!(w, "{name} {k} {t}");
        // (A flush every 256 shown flips: the run is ended by a kill.)
        if matches!(kind, Kind::Shown) && k % 256 == 0 {
            let _ = w.flush();
        }
    }
}

/// The host threads of the title's main loop (frame steps) and render thread (submits).
static STEP_TID: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
static SUBMIT_TID: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// Notes the calling thread as the one of `kind` (step or submit) and starts the sampler once
/// both are known.
fn note_thread(kind: Kind) {
    let slot = match kind { Kind::Step => &STEP_TID, Kind::Submit => &SUBMIT_TID, _ => return };
    if slot.load(Relaxed) != 0 {
        return;
    }
    let tid = unsafe { libc::syscall(libc::SYS_gettid) } as i32;
    slot.store(tid, Relaxed);
    if STEP_TID.load(Relaxed) != 0 && SUBMIT_TID.load(Relaxed) != 0 {
        static STARTED: std::sync::Once = std::sync::Once::new();
        STARTED.call_once(|| {
            let _ = std::thread::Builder::new().name("framepath-sampler".into()).spawn(sampler);
        });
    }
}

/// One sample slot per sampled thread: [state (0 free, 1 asked, 2 taking, 3 done), rip, words..].
const WORDS: usize = 48;
struct Slot { tid: std::sync::atomic::AtomicI32, state: AtomicU64, rip: AtomicU64, words: [AtomicU64; WORDS] }
static SLOTS: [Slot; 2] = [const { Slot { tid: std::sync::atomic::AtomicI32::new(0), state: AtomicU64::new(0), rip: AtomicU64::new(0), words: [const { AtomicU64::new(0) }; WORDS] } }; 2];

unsafe extern "C" fn on_sample(_: i32, _: *mut libc::siginfo_t, context: *mut libc::c_void) {
    use std::sync::atomic::Ordering::{AcqRel, Acquire, Release};
    let errno = unsafe { libc::__errno_location() };
    let saved = unsafe { *errno };
    let tid = unsafe { libc::syscall(libc::SYS_gettid) } as i32;
    if let Some(s) = SLOTS.iter().find(|s| s.tid.load(Acquire) == tid) {
        if !context.is_null() && s.state.compare_exchange(1, 2, AcqRel, Acquire).is_ok() {
            let g = &unsafe { &*(context as *const libc::ucontext_t) }.uc_mcontext.gregs;
            s.rip.store(g[libc::REG_RIP as usize] as u64, Relaxed);
            let sp = g[libc::REG_RSP as usize] as u64;
            let mut buf = [0u64; WORDS];
            let local = libc::iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: std::mem::size_of_val(&buf) };
            let remote = libc::iovec { iov_base: sp as *mut _, iov_len: local.iov_len };
            let n = unsafe { libc::syscall(libc::SYS_process_vm_readv, libc::getpid(), &local, 1, &remote, 1, 0) }.max(0) as usize / 8;
            for (i, w) in s.words.iter().enumerate() { w.store(if i < n { buf[i] } else { 0 }, Relaxed); }
            s.state.store(3, Release);
        }
    }
    unsafe { *errno = saved };
}

/// Every 5 ms: each sampled thread's scheduler state, CPU ticks, kernel wait channel, the HLE
/// wait it is registered in, and its instruction pointer and top stack words (a signal), to
/// `thread-samples.txt` (with `maps.txt` to place the addresses).
fn sampler() {
    use std::sync::atomic::Ordering::{Acquire, Release};
    let Some(dir) = crate::run_dir() else { return };
    let _ = std::fs::copy("/proc/self/maps", dir.join("maps.txt"));
    let Ok(f) = std::fs::File::create(dir.join("thread-samples.txt")) else { return };
    let mut w = std::io::BufWriter::with_capacity(1 << 20, f);
    let signal = libc::SIGRTMIN() + 7;
    unsafe {
        let mut old: libc::sigaction = std::mem::zeroed();
        libc::sigaction(signal, std::ptr::null(), &mut old);
        if old.sa_sigaction != libc::SIG_DFL {
            crate::warn!("frame path: sampling signal {signal} already owned; no stack samples");
            return;
        }
        let mut a: libc::sigaction = std::mem::zeroed();
        a.sa_sigaction = on_sample as *const () as usize;
        a.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK | libc::SA_RESTART;
        libc::sigemptyset(&mut a.sa_mask);
        libc::sigaction(signal, &a, std::ptr::null_mut());
    }
    let tids = [STEP_TID.load(Relaxed), SUBMIT_TID.load(Relaxed)];
    let _ = writeln!(w, "threads step {} submit {}", tids[0], tids[1]);
    crate::info!("frame path: sampling the step thread {} and the submit thread {} every 5 ms", tids[0], tids[1]);
    let mut n = 0u64;
    loop {
        if crate::gpu::shutting_down() { let _ = w.flush(); return; }
        for (i, &tid) in tids.iter().enumerate() {
            let s = &SLOTS[i];
            let path = format!("/proc/self/task/{tid}/");
            let stat = std::fs::read_to_string(format!("{path}stat")).unwrap_or_default();
            // Fields after the command's closing parenthesis: state, ..., utime (14th), stime (15th).
            let rest: Vec<&str> = stat.rsplit_once(')').map(|(_, r)| r.split_whitespace().collect()).unwrap_or_default();
            if rest.is_empty() { continue; }
            let state = rest[0];
            let ticks = rest.get(11).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0) + rest.get(12).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
            let wchan = std::fs::read_to_string(format!("{path}wchan")).unwrap_or_default();
            let hle = crate::thread::THREADS.try_lock().and_then(|g| {
                g.iter().find(|t| t.host_tid.load(Relaxed) == tid as u64).and_then(|t| t.wait.try_lock().and_then(|x| x.as_ref().map(|x| x.what)))
            }).unwrap_or("-");
            // A stack sample (the slot free again once read).
            s.tid.store(tid, Release);
            s.state.store(1, Release);
            let t = now_ns();
            let ok = unsafe { libc::syscall(libc::SYS_tgkill, libc::getpid(), tid, signal) } == 0;
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(3);
            while ok && s.state.load(Acquire) != 3 && std::time::Instant::now() < deadline { std::hint::spin_loop(); }
            let (rip, words) = if s.state.load(Acquire) == 3 {
                (s.rip.load(Relaxed), s.words.iter().map(|x| format!("{:x}", x.load(Relaxed))).collect::<Vec<_>>().join(" "))
            } else { (0, String::new()) };
            // (An unanswered request: the slot stays asked; a late answer is dropped by state.)
            if s.state.load(Acquire) == 3 { s.state.store(0, Release); } else { s.state.store(0, Release); }
            let _ = writeln!(w, "{t} {} {state} {ticks} {} {} {rip:x} {words}", ["step", "submit"][i], if wchan.is_empty() { "0" } else { wchan.trim() }, hle.replace(' ', "_"));
        }
        // Every thread in a memory-map system call or waiting for the kernel's memory-map lock
        // (who holds and who waits: `mmap_lock` contention).
        if let Ok(rd) = std::fs::read_dir("/proc/self/task") {
            let t = now_ns();
            for e in rd.flatten() {
                let path = e.path();
                let wchan = std::fs::read_to_string(path.join("wchan")).unwrap_or_default();
                let sc = std::fs::read_to_string(path.join("syscall")).unwrap_or_default();
                let nr = sc.split_whitespace().next().unwrap_or("");
                // mmap 9, mprotect 10, munmap 11, mremap 25, madvise 28, ioctl 16, fallocate 285
                let mm_call = matches!(nr, "9" | "10" | "11" | "25" | "28" | "16" | "285");
                if mm_call || wchan.contains("rwsem") || wchan.contains("mmap") {
                    let comm = std::fs::read_to_string(path.join("comm")).unwrap_or_default();
                    let fields: Vec<&str> = sc.split_whitespace().collect();
                    // ioctl's request (second argument) says which (PAGEMAP_SCAN, uffd ioctls, the GPU's).
                    let arg1 = if nr == "16" { fields.get(2).copied().unwrap_or("") } else { "" };
                    let _ = writeln!(w, "{t} all {} {} {nr} {arg1} {}", e.file_name().to_string_lossy(), comm.trim().replace(' ', "_"), if wchan.is_empty() { "0" } else { wchan.trim() });
                }
            }
        }
        n += 1;
        if n % 200 == 0 { let _ = w.flush(); }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}
