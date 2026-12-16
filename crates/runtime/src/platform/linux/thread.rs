use super::*;

pub fn enter(t: &'static GuestThread) {
    CURRENT.with(|c| c.set(Some(t)));
    crate::tls::set_current_tp(t.tp.load(Ordering::SeqCst));
    crate::log::set_thread_name(&t.name());
    crate::platform::fpu::enter();
    t.host_tid.store(unsafe { libc::syscall(libc::SYS_gettid) } as u64, Ordering::SeqCst);
    // `tune guest_cpus` (AUTO: `prio::auto_guest_cpus`) for the title's threads as they start, as
    // Windows applies it. Until 2026-12-02 Linux never applied it: `DS_GUEST_CPUS` changed nothing.
    let cpus = crate::gpu::tune::guest_cpus();
    if cpus != 0 {
        if let Some(set) = guest_set(cpus) {
            if unsafe { libc::sched_setaffinity(0, std::mem::size_of_val(&set), &set) } != 0 {
                crate::warn!("guest thread affinity {cpus:#x}: {}", std::io::Error::last_os_error());
            }
        }
    }
    let nice = nice_for(&t.name());
    if nice > 0 && unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, nice) } != 0 {
        crate::warn!("guest thread '{}' nice {nice}: {}", t.name(), std::io::Error::last_os_error());
    }
}

/// `DS_JOB_NICE=<0-19>` (Linux; default 12; 0 off): the title's job workers ("JobWorker" in the
/// name) at that nice value, below the GPU front end's threads at 0. Job workers at 12,
/// user spot, P116, 6 interleaved runs each (2026-12-04): 58.05 / low 42.9 against 57.77 / 41.5 at
/// 0 (5 against 0 level there; 57.70 / 41.5, 3 runs). Windows runs the front end above
/// normal (`tune cp_priority` 1, the default), so that the graphics command processor and its
/// recording workers come first when the title's job workers and the front end oversubscribe the
/// CPUs; `SetThreadPriority` does nothing here (no silent realtime elevation), and an unprivileged
/// process can't raise a thread above nice 0 (RLIMIT_NICE 0 on Bazzite) or lower a raised nice
/// again, so the title's threads go down instead. In the fight at the benchmark spot a worker's chunk
/// the GPU waited for ran 4.9 ms for 2.5 ms of CPU (P538 timeline, 2026-12-04).
fn nice_for(name: &str) -> i32 {
    static N: std::sync::OnceLock<i32> = std::sync::OnceLock::new();
    let jobs = *N.get_or_init(|| {
        let v = std::env::var("DS_JOB_NICE").ok().and_then(|v| v.trim().parse::<i32>().ok()).unwrap_or(12).clamp(0, 19);
        if v != 0 {
            crate::info!("guest threads' nice: job workers {v} (DS_JOB_NICE)");
        }
        v
    });
    if jobs > 0 && name.contains("JobWorker") { jobs } else { 0 }
}

/// Whether any guest thread is lowered (`nice_for`): host threads are then spawned from one at
/// nice 0 (`spawn_host`).
fn niced() -> bool {
    nice_for("JobWorker") > 0
}

/// The calling thread's nice value (0 when unknown).
fn own_nice() -> i32 {
    unsafe {
        *libc::__errno_location() = 0;
        let n = libc::getpriority(libc::PRIO_PROCESS, 0);
        if *libc::__errno_location() != 0 { 0 } else { n }
    }
}

type SpawnJob = (String, usize, Box<dyn FnOnce() + Send>, std::sync::mpsc::Sender<std::io::Result<()>>);

/// A host thread at nice 0 that spawns host threads for lowered guest threads (`spawn_host`): a
/// Linux thread starts with its creator's nice, which it could never lower again, so a GPU
/// front-end thread a guest thread starts (a queue's command processor, its workers) would
/// otherwise run at the title's lowered priority.
static SPAWNER: Mutex<Option<std::sync::mpsc::Sender<SpawnJob>>> = Mutex::new(None);

/// Starts the spawner (`SPAWNER`) when guest threads are lowered; on a host thread at nice 0,
/// before the title's first thread.
pub fn start_spawner() {
    if !niced() || SPAWNER.lock().is_some() {
        return;
    }
    let (tx, rx) = std::sync::mpsc::channel::<SpawnJob>();
    let r = std::thread::Builder::new().name("host-spawner".into()).spawn(move || {
        for (name, stack, f, done) in rx {
            let _ = done.send(spawn_direct(&name, stack, f));
        }
    });
    match r {
        Ok(_) => *SPAWNER.lock() = Some(tx),
        Err(e) => crate::warn!("host spawner thread: {e}"),
    }
}

/// `DS_JOB_NICE` census (once, from any thread): every thread of the process
/// with a nice above 0, by name, and how many guest threads are lowered.
pub fn nice_census() -> String {
    let Ok(dir) = std::fs::read_dir("/proc/self/task") else { return String::new() };
    let guest: std::collections::HashSet<u64> = THREADS.lock().iter().map(|t| t.host_tid.load(Ordering::Relaxed)).collect();
    let (mut lowered_guest, mut host_ok) = (0, 0);
    let mut host_low: Vec<String> = Vec::new();
    for e in dir.flatten() {
        let Ok(tid) = e.file_name().to_string_lossy().parse::<u64>() else { continue };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/self/task/{tid}/stat")) else { continue };
        let Some(close) = stat.rfind(')') else { continue };
        let name = stat[stat.find('(').map_or(0, |i| i + 1)..close].to_string();
        // Fields after the name: state is field 3; nice is field 19.
        let nice: i32 = stat[close + 2..].split(' ').nth(16).and_then(|v| v.parse().ok()).unwrap_or(0);
        if guest.contains(&tid) {
            lowered_guest += (nice > 0) as u32;
        } else if nice > 0 {
            host_low.push(format!("{name} {nice}"));
        } else {
            host_ok += 1;
        }
    }
    format!("nice census: {lowered_guest} of {} guest threads lowered; host threads at 0: {host_ok}, lowered: {} [{}]", guest.len(), host_low.len(), host_low.join(", "))
}

/// The CPU set of `mask` (host logical CPU numbers; 0: all) within the process's launch
/// affinity, which is a ceiling, including for live guest_cpus overrides.
fn guest_set(mask: u64) -> Option<libc::cpu_set_t> {
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    if unsafe { libc::sched_getaffinity(std::process::id() as _, std::mem::size_of_val(&set), &mut set) } != 0 {
        crate::warn!("read process CPU affinity: {}", std::io::Error::last_os_error());
        return None;
    }
    if mask != 0 {
        for cpu in 0..libc::CPU_SETSIZE as usize {
            if cpu >= 64 || mask & (1 << cpu) == 0 { unsafe { libc::CPU_CLR(cpu, &mut set) }; }
        }
    }
    Some(set)
}

pub fn apply_guest_cpus(mask: u64) {
    // The mask uses host logical CPU numbers, matching the development control on Windows.
    let tids: Vec<_> = THREADS.lock().iter().filter(|t| t.exited.try_lock().is_some_and(|e| e.is_none()))
        .map(|t| t.host_tid.load(Ordering::Relaxed) as libc::pid_t).filter(|&t| t != 0).collect();
    let Some(set) = guest_set(mask) else { return };
    for tid in tids {
        if unsafe { libc::sched_setaffinity(tid, std::mem::size_of_val(&set), &set) } != 0 {
            crate::warn!("thread {tid} affinity {mask:#x}: {}", std::io::Error::last_os_error());
        }
    }
}

pub fn apply_power_optout(_on: bool) {
    crate::warn!("Windows power-throttling control is unavailable on Linux");
}
pub fn sampler_priority() {
    crate::warn!("Linux sampler priority elevation is not implemented");
}
pub fn short_sleep(d: std::time::Duration) {
    if d.is_zero() { std::thread::yield_now(); } else { std::thread::sleep(d); }
}

pub struct Waker { signaled: Mutex<bool>, cv: Condvar }
impl Waker {
    pub fn new() -> Self { Self { signaled: Mutex::new(false), cv: Condvar::new() } }
    pub fn wake(&self) { *self.signaled.lock() = true; self.cv.notify_one(); }
}
pub fn sleep_or_wake(d: std::time::Duration, waker: &Waker) -> bool {
    let deadline = std::time::Instant::now() + d;
    let mut signaled = waker.signaled.lock();
    while !*signaled {
        if waker.cv.wait_until(&mut signaled, deadline).timed_out() && !*signaled { return false; }
    }
    *signaled = false;
    true
}

pub fn spawn_host(name: &str, stack_size: usize, f: Box<dyn FnOnce() + Send>) -> std::io::Result<()> {
    // (From a lowered thread: through the spawner at nice 0, `start_spawner`.)
    if niced() && own_nice() > 0 {
        let tx = SPAWNER.lock().clone();
        if let Some(tx) = tx {
            let (dtx, drx) = std::sync::mpsc::channel();
            if tx.send((name.to_string(), stack_size, f, dtx)).is_ok() {
                return drx.recv().unwrap_or_else(|_| Err(std::io::Error::other("host spawner gone")));
            }
            return Err(std::io::Error::other("host spawner gone"));
        }
    }
    spawn_direct(name, stack_size, f)
}

fn spawn_direct(name: &str, stack_size: usize, f: Box<dyn FnOnce() + Send>) -> std::io::Result<()> {
    std::thread::Builder::new().name(name.into()).stack_size(stack_size).spawn(move || {
        let _signals = crate::platform::signals::SignalStack::new().expect("guest signal stack");
        f();
    }).map(|_| ())
}

#[cfg(test)]
mod tests {
    #[test]
    fn wake_before_sleep_is_retained_and_auto_reset() {
        let w = super::Waker::new();
        w.wake();
        assert!(super::sleep_or_wake(std::time::Duration::ZERO, &w));
        assert!(!super::sleep_or_wake(std::time::Duration::from_millis(1), &w));
    }

    #[test]
    fn native_guest_thread_tls_join_and_exit() {
        use crate::thread;
        use std::sync::atomic::Ordering;
        unsafe extern "sysv64" fn entry(value: u64, _unused: u64) -> u64 {
            let tp: u64;
            unsafe { std::arch::asm!("mov {}, gs:[0x1480]", out(reg) tp, options(nostack, readonly, preserves_flags)); }
            let me = thread::current().unwrap();
            if tp != me.tp.load(Ordering::Relaxed) || unsafe { *(tp as *const u64) } != tp { return 0; }
            // This host allocation must still use libc's FS while guest GS is installed.
            let host = vec![value; 64];
            if value & 1 != 0 { thread::exit_current(host[31] + 1); }
            host[31] + 1
        }
        crate::tls::init_slot().unwrap();
        let threads: Vec<_> = (40..48).map(|value| {
            let t = thread::new_thread("linux-guest-test", entry as *const () as u64, value, 1 << 20, 700);
            thread::spawn(t).unwrap();
            (t, value)
        }).collect();
        for (t, value) in threads { assert_eq!(thread::join(t), value + 1); }
    }

}

/// The native renderer's own threads on the front end's logical CPUs (`gpu::tune::cp_cpus`, by
/// default one last-level cache's, `gpu::prio::auto_cpus`), as upstream's `pin_native` places
/// them on Windows: by host thread id with `sched_setaffinity`. `DS_NATIVE_AFFINITY=<hex mask>`
/// another mask, `0` none.
pub fn pin_native() {
    let name = std::thread::current().name().unwrap_or("").to_string();
    let tid = unsafe { libc::syscall(libc::SYS_gettid) } as i32;
    let mut v = NATIVE_PINNED.lock();
    let m = placed(&name, WALK_CORE.load(Ordering::Relaxed));
    if m != 0 {
        set_cpus(tid, m);
    }
    v.retain(|&(t, _)| std::path::Path::new(&format!("/proc/self/task/{t}")).exists());
    if matches!(name.as_str(), "native-record" | "native-submit" | "native-guest" | "native-snaps" | "native-grave") {
        NATIVE_OTHERS.lock().push((tid as u32, name.clone()));
    }
    v.push((tid as usize, name));
}

/// The native threads `pin_native` placed: their host thread ids and names (`walk_core`).
static NATIVE_PINNED: Mutex<Vec<(usize, String)>> = Mutex::new(Vec::new());

/// The host thread ids of the native threads `pin_native` placed.
pub fn native_thread_ids() -> Vec<u32> {
    NATIVE_PINNED.lock().iter().map(|&(t, _)| t as u32).collect()
}

/// The native threads the guest profiler does not list itself: host thread ids and names.
pub static NATIVE_OTHERS: Mutex<Vec<(u32, String)>> = Mutex::new(Vec::new());

/// The walk's core (`walk_core`) while it has one: its logical CPUs; 0 none.
static WALK_CORE: AtomicU64 = AtomicU64::new(0);

fn placed(name: &str, core: u64) -> u64 {
    if core == 0 {
        return native_mask();
    }
    if name == "native-walk" {
        return core;
    }
    let base = match native_mask() {
        0 => crate::gpu::prio::process_mask(),
        m => m,
    };
    base & !core
}

fn last_core() -> (u64, u32) {
    let base = match native_mask() {
        0 => crate::gpu::prio::process_mask(),
        m => m,
    };
    let within: Vec<u64> = (0..64).map(crate::gpu::prio::core_mask).take_while(|&c| c != 0).filter(|&c| c & base == c).collect();
    (within.iter().copied().max_by_key(|c| c.trailing_zeros()).unwrap_or(0), within.len() as u32)
}

pub fn walk_core_fits() -> bool {
    native_mask() != 0 && last_core().1 >= 4
}

pub fn walk_core(on: bool) {
    let (core, cores) = last_core();
    if on && (core == 0 || cores < 2) {
        crate::warn!("native: the walk's core not set (no physical core of its own beside others in the native threads' CPUs {:#x})", native_mask());
        return;
    }
    let v = NATIVE_PINNED.lock();
    WALK_CORE.store(if on { core } else { 0 }, Ordering::Relaxed);
    let all = match native_mask() {
        0 => crate::gpu::prio::process_mask(),
        m => m,
    };
    for (t, name) in v.iter() {
        let m = match placed(name, if on { core } else { 0 }) {
            0 => all,
            m => m,
        };
        set_cpus(*t as i32, m);
    }
    crate::info!("native: the walk on a core of its own {} (walkcore): its CPUs {core:#x}, {} native threads placed", if on { "on" } else { "off" }, v.len());
}

fn native_mask() -> u64 {
    static MASK: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MASK.get_or_init(|| {
        let m = match std::env::var("DS_NATIVE_AFFINITY") {
            Ok(v) => u64::from_str_radix(v.trim().trim_start_matches("0x"), 16).unwrap_or(0),
            Err(_) => match crate::gpu::tune::cp_cpus() {
                crate::gpu::prio::CPUS_AUTO => crate::gpu::prio::auto_cpus(),
                m => m,
            },
        };
        crate::info!("native: the native renderer's threads on logical CPUs {m:#x} (0: all; DS_NATIVE_AFFINITY=<hex mask> another, 0 none)");
        m
    })
}

fn set_cpus(tid: i32, mask: u64) {
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    for cpu in 0..64usize {
        if mask & (1 << cpu) != 0 {
            unsafe { libc::CPU_SET(cpu, &mut set) };
        }
    }
    if unsafe { libc::sched_setaffinity(tid, std::mem::size_of_val(&set), &set) } != 0 {
        crate::warn!("native: thread {tid} CPUs {mask:#x}: {}", std::io::Error::last_os_error());
    }
}
