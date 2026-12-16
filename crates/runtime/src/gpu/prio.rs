//! Host scheduling of the GPU front end's threads: their priority (`tune
//! cp_priority`) and the logical CPUs they may run on (`tune cp_cpus`).
//! The console's command processors are hardware beside the CPU cores,
//! while here they are threads that queue behind the title's (13 job
//! workers that spin before they sleep) and other processes' threads
//! whenever the host's CPUs are oversubscribed.
//!
//! By default (`cp_cpus` AUTO) they run on the logical CPUs of one
//! last-level-cache group when the machine has several (a Ryzen CCD): the
//! front end's threads share most of their data, which then stays in one L3,
//! and the title's spinning job workers mostly run elsewhere (FINDINGS.md
//! 2026-10-16: -11% CPU per command, +6.7% flips/s on a 5900X). The title's
//! threads then run on the other groups (`tune guest_cpus` AUTO,
//! `auto_guest_cpus`): with its job workers sleeping when idle they fit
//! there, and the front end's recorders no longer share cores with them
//! (FINDINGS.md 2026-10-24: +4% at a vista).

use std::cell::Cell;

/// `tune cp_cpus` value for the automatic choice (`auto_cpus`).
pub const CPUS_AUTO: u64 = u64::MAX - 1;

thread_local! {
    /// The priority level and `cp_cpus` value this thread last applied.
    static APPLIED: Cell<(u64, u64)> = const { Cell::new((u64::MAX, u64::MAX)) };
    /// The graphics queue's command processor (`tune cp_priority 3`).
    static MAIN: Cell<bool> = const { Cell::new(false) };
    /// A compute queue's command processor (`tune acb_cpus`).
    static COMPUTE: Cell<bool> = const { Cell::new(false) };
    /// That compute queue (`tune acb50_cpus`).
    static QUEUE: Cell<u32> = const { Cell::new(0) };
    /// A parallel worker of the graphics command processor (`slice_us`).
    static GFX_WORKER: Cell<bool> = const { Cell::new(false) };
}

/// The calling thread is a parallel worker of the graphics command processor.
pub fn set_graphics_worker() {
    GFX_WORKER.with(|m| m.set(true));
}

/// `DS_FE_SLICE_US=<us>` (Linux; default 0, the kernel's base slice, and 200 with AMD graphics,
/// `linux_main::LINUX_AMD_DEFAULTS`; 100 to 100000): the graphics
/// command processor and its parallel workers ask the fair scheduler for this time slice
/// (`sched_setattr`'s `sched_runtime`, honoured since Linux 6.12). A woken thread whose slice is
/// shorter than the running thread's preempts it, where with equal slices it can wait until the other's slice ends
/// (3 ms with 12 logical CPUs). In the Steam machine's backdrop stretch (P636 timeline, 30 flips,
/// 2026-12-08) ~2 chunks a flip started 0.1-1.5 ms after the rest of their run, their workers idle
/// before, and the graphics command processor waited for them.
#[cfg(target_os = "linux")]
fn apply_slice() {
    thread_local! { static DONE: Cell<bool> = const { Cell::new(false) }; }
    if DONE.with(|d| d.get()) {
        return;
    }
    static CFG: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let us = *CFG.get_or_init(|| {
        let us = std::env::var("DS_FE_SLICE_US").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(0);
        let us = if us == 0 { 0 } else { us.clamp(100, 100_000) };
        if us > 0 {
            crate::info!("gpu: the graphics command processor and its workers with a {us} us time slice (DS_FE_SLICE_US)");
        }
        us
    });
    if us == 0 {
        return;
    }
    let gfx = MAIN.with(|m| m.get()) || GFX_WORKER.with(|m| m.get());
    if !gfx {
        return;
    }
    DONE.with(|d| d.set(true));
    // (`struct sched_attr`, SCHED_ATTR_SIZE_VER0.)
    #[repr(C)]
    struct SchedAttr {
        size: u32,
        policy: u32,
        flags: u64,
        nice: i32,
        priority: u32,
        runtime: u64,
        deadline: u64,
        period: u64,
    }
    // (Its nice kept: an unprivileged thread can't lower it.)
    let nice = unsafe {
        *libc::__errno_location() = 0;
        let n = libc::getpriority(libc::PRIO_PROCESS, 0);
        if *libc::__errno_location() != 0 { 0 } else { n }
    };
    let a = SchedAttr { size: std::mem::size_of::<SchedAttr>() as u32, policy: libc::SCHED_OTHER as u32, flags: 0, nice, priority: 0, runtime: us * 1000, deadline: 0, period: 0 };
    let r = unsafe { libc::syscall(libc::SYS_sched_setattr, 0, &a as *const SchedAttr, 0u32) };
    static SET: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if r != 0 {
        static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            crate::warn!("gpu: time slice {us} us not set ({})", std::io::Error::last_os_error());
        }
    } else if SET.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 2 {
        crate::info!("gpu: time slice {us} us set on {}", crate::log::thread_name());
    }
}

/// The calling thread is compute queue `id`'s command processor.
pub fn set_compute(id: u32) {
    COMPUTE.with(|m| m.set(true));
    QUEUE.with(|m| m.set(id));
}

/// The calling thread is a parallel worker of compute queue `id`'s command
/// processor: placed as that command processor is. (On the front end's
/// CPUs, beside the graphics command processor and its eight workers, they
/// cost 1-3%: 1-1's Castlewall 27.99 against 28.42 fps, InsideL Village
/// 27.87 against 28.68, the Gatehouse Hall level; FINDINGS.md 2026-11-02.)
pub fn set_compute_worker(id: u32) {
    set_compute(id);
}

/// The physical cores of processor group 0 with their efficiency classes (`core_groups`, once).
fn core_info() -> &'static [(u64, u8)] {
    static C: std::sync::OnceLock<Vec<(u64, u8)>> = std::sync::OnceLock::new();
    C.get_or_init(core_groups)
}

/// The physical cores of processor group 0 (`core_groups`, once).
fn cores() -> &'static [u64] {
    static C: std::sync::OnceLock<Vec<u64>> = std::sync::OnceLock::new();
    C.get_or_init(|| core_info().iter().map(|c| c.0).collect())
}

/// The graphics command processor's own physical core, both its logical CPUs (0: none). It is
/// the critical path: the other front-end threads and the title's threads keep off that core
/// (`apply`, `auto_guest_cpus`), so it neither shares the core with another busy thread nor
/// moves between cores. `DS_GFX_OWN_CORE=0` off, `=1` on whatever the core count; by default on
/// Windows with 12 physical cores or more in the process's mask (on Linux only with `=1`) (on fewer, a core is too large a part of
/// the machine for the title's and the workers' threads to give up; not measured). The last core
/// of the most performant efficiency class, inside the front end's last-level-cache group when
/// it has one (`auto_cpus`). An explicit `DS_GFX_CPUS` replaces it.
/// i9-14900KF (8 P-cores with SMT, 16 E-cores; Windows, RTX 4090), 1080p Low, 60 FPS limit,
/// 2026-12-04: core 7 (CPUs 14-15) standing 59.7 fps against 57.6-57.7, walking 53.3 and 52.7
/// against 48-52 (the unified-memory session's walks: 53.35 against 51.85, 4 runs each); only
/// CPU 14 of it 58.7 standing; core 4 (CPUs 8-9, one of the two Windows favours) 52.4 walking.
pub fn own_core() -> u64 {
    static MASK: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MASK.get_or_init(|| {
        let pinned = std::env::var("DS_GFX_CPUS").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(0) != 0;
        let switch = std::env::var("DS_GFX_OWN_CORE").ok();
        let switch = switch.as_deref().map(str::trim);
        if pinned || switch == Some("0") {
            return 0;
        }
        // (Linux: only with `DS_GFX_OWN_CORE=1`. The defaults that go with the own core,
        // `own_core_defaults`, were measured on Windows only, and whole runs on workers among
        // them drew wrongly on Linux.)
        if !cfg!(windows) && switch != Some("1") {
            return 0;
        }
        let process = process_mask();
        let front = auto_cpus();
        let within = if front != 0 { front & process } else { process };
        let m = own_core_of(core_info(), within, switch == Some("1"));
        if m != 0 {
            crate::info!("gpu: the graphics command processor on a core of its own, logical CPUs {m:#x}; the other front-end and the title's threads off it (`DS_GFX_OWN_CORE=0` off)");
        }
        m
    })
}

/// The graphics command processor has a core of its own (`own_core`): the machines whose walk
/// set the defaults that go with it, `DS_PAR_WEIGHT=1000` (`par::main_weight`), `DS_PAR_WAKE=1`
/// (`par::direct_wake`), `DS_FE2_DEDUP=3` (`fe2::dedup_mode`) and `DS_FE2_FOLLOW=2`
/// (`fe2::follow_mode`); each switch's own variable overrides it. Measured together on the
/// i9-14900KF and RTX 4090 (Windows), 1080p Low, 60 FPS limit, walking, 2026-12-05 (um-12):
/// 54.4 and 54.6 fps, 1% lows 27.3 and 28.2, against 52.9-54.0 and 24.3-32.0 in five runs
/// without them (2026-12-04, um-6 to um-9: each alone +0.3 to +0.8). Not measured on the 6-core
/// Steam machine, where the own core is off and they stay off.
pub fn own_core_defaults() -> bool {
    own_core() != 0
}

/// Hybrid CPUs (cores of two or more efficiency classes) with the graphics command processor on
/// a core of its own (`own_core`): the front end's other threads on the most performant class's
/// cores (this mask, that core left out), the compute queues' command processors and workers on
/// every CPU but that core, and the title's threads (`auto_guest_cpus`: the CPUs the front end
/// leaves) and the upload helpers (`hybrid_back`) on the efficient cores. 0: not split.
/// `DS_HYBRID_SPLIT=0` off; an explicit `DS_CP_CPUS`, `DS_ACB_CPUS`, `DS_GUEST_CPUS` or
/// `DS_UPLOAD_CPUS` replaces its part. i9-14900KF (8 P-cores with SMT, 16 E-cores) and RTX 4090
/// (Windows), 1080p Low, 60 FPS limit, walking, 2026-12-06 (um-53p, the same split by those
/// variables): 59.2 and 59.3 fps, 1% lows 42.6 and 42.7, 378-396 ms lost to late frames, against
/// 58.8-58.9, 37.5-41.4 and 468-499 ms in four runs without it; every window of the walk lower.
pub fn hybrid_front() -> u64 {
    static MASK: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MASK.get_or_init(|| {
        if std::env::var("DS_HYBRID_SPLIT").ok().as_deref().map(str::trim) == Some("0") {
            return 0;
        }
        let own = own_core();
        let (top, _) = class_masks();
        let m = top & !own;
        if own == 0 || m == 0 || hybrid_classes_one() {
            return 0;
        }
        crate::info!("gpu: hybrid CPU: the front end on the performant cores' logical CPUs {m:#x}, the title's threads and the upload helpers on the efficient cores' {:#x} (`DS_HYBRID_SPLIT=0` off)", class_masks().1);
        m
    })
}

/// The efficient cores `hybrid_front` leaves to the title and the upload helpers (0: not split).
pub fn hybrid_back() -> u64 {
    if hybrid_front() == 0 {
        0
    } else {
        class_masks().1
    }
}

/// The process's cores of the most and of the least performant efficiency class, as CPU masks.
fn class_masks() -> (u64, u64) {
    let process = process_mask();
    let inside: Vec<(u64, u8)> = core_info().iter().copied().filter(|&(m, _)| m != 0 && m & process == m).collect();
    let (Some(top), Some(low)) = (inside.iter().map(|c| c.1).max(), inside.iter().map(|c| c.1).min()) else { return (0, 0) };
    let of = |k: u8| inside.iter().filter(|c| c.1 == k).fold(0u64, |a, c| a | c.0);
    (of(top), of(low))
}

/// The process's cores are all of one efficiency class.
fn hybrid_classes_one() -> bool {
    let (top, low) = class_masks();
    top == low
}

/// The core `own_core` picks among `cores` (mask, efficiency class) inside `within`: the last of
/// the highest class, with 12 or more cores inside it (any number with `always`); 0 otherwise.
fn own_core_of(cores: &[(u64, u8)], within: u64, always: bool) -> u64 {
    let inside: Vec<(u64, u8)> = cores.iter().copied().filter(|&(m, _)| m != 0 && m & within == m).collect();
    if inside.len() < 2 || (!always && inside.len() < 12) {
        return 0;
    }
    let top = inside.iter().map(|c| c.1).max().unwrap_or(0);
    inside.iter().filter(|c| c.1 == top).max_by_key(|c| c.0.trailing_zeros()).map_or(0, |c| c.0)
}

/// `cpus` (0: the process's own mask) without the graphics command processor's own core
/// (`own_core`), unless nothing would be left.
fn off_own_core(cpus: u64, own: u64) -> u64 {
    if own == 0 {
        return cpus;
    }
    let base = if cpus == 0 { process_mask() } else { cpus };
    let rest = base & !own;
    if rest == 0 { cpus } else { rest }
}

/// The index of the physical core holding logical CPU `cpu` (the CPU
/// itself when the cores are unknown).
pub fn core_of(cpu: usize) -> usize {
    cores().iter().position(|&m| cpu < 64 && m >> cpu & 1 != 0).unwrap_or(cpu)
}

/// The logical CPUs of physical core `core` (0 when unknown).
pub fn core_mask(core: usize) -> u64 {
    cores().get(core).copied().unwrap_or(0)
}

/// The calling thread's role: 0 the graphics queue's command processor, 1
/// one of its parallel workers (or any other thread), 2 queue 0x50's
/// command processor or workers, 3 another compute queue's (`fe2::take_run`:
/// queue 0x50's takes arm nothing).
#[inline]
pub fn role() -> u32 {
    if MAIN.with(|m| m.get()) {
        0
    } else if COMPUTE.with(|c| c.get()) {
        if QUEUE.with(|q| q.get()) == 0x50 { 2 } else { 3 }
    } else {
        1
    }
}

/// The calling thread is the graphics queue's command processor.
pub fn set_main() {
    MAIN.with(|m| m.set(true));
}

/// Applies `tune cp_priority` and `tune cp_cpus` to the calling thread if
/// they changed since this thread last looked (two relaxed loads otherwise).
/// `cp_priority 3`: above normal for the graphics command processor only
/// (the critical path), normal for the other front-end threads.
#[inline]
pub fn apply() {
    #[cfg(target_os = "linux")]
    apply_slice();
    let level = match super::tune::cp_priority() {
        3 => MAIN.with(|m| m.get()) as u64,
        p => p,
    };
    let mut cpus = match super::tune::cp_cpus() {
        CPUS_AUTO => match hybrid_front() {
            0 => auto_cpus(),
            h => h,
        },
        m => m,
    };
    if COMPUTE.with(|c| c.get()) {
        match super::tune::acb_cpus() {
            // (A hybrid split: every CPU but the graphics CP's core, below, for the default too. The
            // title's CPUs (1) are the efficient cores there: um-54p's compute queues and their
            // workers ran on them beside the title, 590 and 753 ms lost in the walk's first 20 s
            // against 378-396 with every CPU but core 7 (um-53p hEP), 2026-12-06.)
            0 | 1 if hybrid_front() != 0 => cpus = 0,
            0 => {}
            1 => {
                let g = auto_guest_cpus();
                if g != 0 {
                    cpus = g;
                }
            }
            m => cpus = m,
        }
        // Queue 0x50 (the particle system: on the vista's critical path)
        // on CPUs of its own (`tune acb50_cpus`; 0: as the other queues).
        let own = super::tune::acb50_cpus();
        if own != 0 && QUEUE.with(|q| q.get()) == 0x50 {
            cpus = own;
        }
    }
    // The graphics command processor on CPUs of its own (`DS_GFX_CPUS=<mask>`,
    // decimal; unset or 0: its own core, `own_core`, or as the other front-end
    // threads), e.g. the P-cores of a hybrid CPU while its parallel workers stay
    // anywhere. The other front-end threads keep off its own core.
    let main = MAIN.with(|m| m.get());
    if !main {
        cpus = off_own_core(cpus, own_core());
    }
    if main {
        static GFX: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        let own = *GFX.get_or_init(|| {
            let m = std::env::var("DS_GFX_CPUS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0);
            if m != 0 {
                crate::info!("gpu: the graphics command processor on logical CPUs {m:#x} (DS_GFX_CPUS)");
            }
            m
        });
        if own != 0 {
            cpus = own;
        } else if own_core() != 0 {
            cpus = own_core();
        }
    }
    let want = (level, cpus);
    let had = APPLIED.with(|a| a.replace(want));
    if had != want {
        set(had, want);
    }
}

#[cold]
fn set(had: (u64, u64), want: (u64, u64)) {
    use crate::platform::os::Win32::System::Threading::{GetCurrentProcess, GetCurrentThread, GetProcessAffinityMask, SetThreadAffinityMask, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL, THREAD_PRIORITY_HIGHEST, THREAD_PRIORITY_NORMAL};
    if had.0 != want.0 {
        let p = match want.0 {
            0 => THREAD_PRIORITY_NORMAL,
            1 => THREAD_PRIORITY_ABOVE_NORMAL,
            _ => THREAD_PRIORITY_HIGHEST,
        };
        if unsafe { SetThreadPriority(GetCurrentThread(), p) } == 0 {
            crate::warn!("gpu: thread priority {p} not set ({})", std::io::Error::last_os_error());
        }
    }
    // (A first "all CPUs" is skipped on Windows, where a thread starts with the process's mask.
    // A Linux thread inherits its creator's: a front-end thread a guest thread started kept
    // `guest_cpus`, 2026-12-02.)
    if had.1 != want.1 && (cfg!(target_os = "linux") || !(had.1 == u64::MAX && want.1 == 0)) {
        // 0: the process's own mask (all of its CPUs).
        let mut mask = want.1 as usize;
        if mask == 0 {
            let (mut process, mut system) = (0usize, 0usize);
            if unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut process, &mut system) } == 0 {
                return;
            }
            mask = process;
        }
        if unsafe { SetThreadAffinityMask(GetCurrentThread(), mask) } == 0 {
            crate::warn!("gpu: thread affinity {mask:#x} not set ({})", std::io::Error::last_os_error());
        }
    }
}

/// The upload helpers' placement (`images::upload_async_sender`), applied by each helper as it
/// starts. `DS_UPLOAD_CPUS=<mask>` (decimal; 0: anywhere; unset: the efficient cores of a hybrid
/// split, `hybrid_back`, else anywhere). In the
/// walk's streaming burst the helpers upload ~22 ms a flip among the graphics queue's chunk
/// workers, whose recording then takes 2.8 times as long for 1.2 times the commands.
pub fn apply_upload_helper() {
    use crate::platform::os::Win32::System::Threading::{GetCurrentThread, SetThreadAffinityMask};
    thread_local! { static DONE: Cell<bool> = const { Cell::new(false) }; }
    if DONE.with(|d| d.replace(true)) {
        return;
    }
    static CFG: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let mask = *CFG.get_or_init(|| {
        let mask = std::env::var("DS_UPLOAD_CPUS").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or_else(hybrid_back);
        if mask != 0 {
            crate::info!("images: upload helpers on logical CPUs {mask:#x} (0: all) (DS_UPLOAD_CPUS)");
        }
        mask
    });
    if mask != 0 && unsafe { SetThreadAffinityMask(GetCurrentThread(), mask as usize) } == 0 {
        crate::warn!("images: upload helper affinity {mask:#x} not set ({})", std::io::Error::last_os_error());
    }
}

/// Where the precompile threads (`precompile`'s workers: translations and pipelines made in the
/// background, at the lowest priority) run: `DS_BG_CPUS=<mask>` (decimal; 0: anywhere, as before
/// 2026-12-07; unset: the efficient cores of a hybrid split, `hybrid_back`, else anywhere). Their
/// priority keeps them off busy CPUs, not off the idle hyperthread of a busy core: at the
/// desktop's enemy attack (walk frames ~1100, D8P timeline d8t-1) a particle effect's ~250
/// shaders were translated on the ten of them, up to 208 ms of their CPU in a 23.8 ms frame, and
/// in such frames the graphics command processor's CPU per command rose 27%, its chunk workers'
/// 47%, queue 0x50's workers' 27%, against frames without them. A command processor waiting for
/// one of their pipelines widens that thread to `background_boosted_cpus` for the job
/// (`precompile::boost`).
pub fn background_cpus() -> u64 {
    static MASK: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MASK.get_or_init(|| {
        let m = std::env::var("DS_BG_CPUS").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or_else(hybrid_back);
        if m != 0 {
            crate::info!("gpu: precompile threads on logical CPUs {m:#x}, wider while a command processor waits for their job (`DS_BG_CPUS=0`: anywhere)");
        }
        m
    })
}

/// The CPUs a precompile thread may use while a command processor waits for its job: every CPU
/// of the process but the graphics command processor's own core (`own_core`).
pub fn background_boosted_cpus() -> u64 {
    off_own_core(process_mask(), own_core())
}

/// Puts the calling precompile thread on `background_cpus` (nothing when those are 0).
pub fn apply_background() {
    use crate::platform::os::Win32::System::Threading::{GetCurrentThread, SetThreadAffinityMask};
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let mask = background_cpus();
    if mask != 0 && unsafe { SetThreadAffinityMask(GetCurrentThread(), mask as usize) } == 0 && !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        crate::warn!("gpu: precompile thread affinity {mask:#x} not set ({})", std::io::Error::last_os_error());
    }
}

/// How many logical CPUs the process may use, for sizing worker pools: the
/// launch mask on Linux (`os::launch_cpu_mask`), not the calling thread's, which
/// a pin (`tune cp_cpus`, `DS_GFX_CPUS`) narrows; `available_parallelism`
/// elsewhere (process-wide there).
pub fn logical_cpus() -> Option<usize> {
    #[cfg(target_os = "linux")]
    {
        let n = crate::platform::os::launch_cpu_mask().count_ones() as usize;
        if n > 0 {
            return Some(n);
        }
    }
    std::thread::available_parallelism().ok().map(|n| n.get())
}

/// The logical CPUs `cp_cpus` AUTO stands for: the first last-level-cache
/// groups (in CPU order) holding at least min(12, half the process's CPUs),
/// when there are two or more such groups; 0 (all) otherwise. Logged once.
pub fn auto_cpus() -> u64 {
    static MASK: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MASK.get_or_init(|| {
        let process = process_mask();
        let groups = l3_groups();
        let m = choose(&groups, process);
        let list: Vec<String> = groups.iter().map(|g| format!("{g:#x}")).collect();
        if m == 0 {
            crate::info!("gpu: front-end threads on all logical CPUs (last-level caches over CPUs {})", if list.is_empty() { "unknown".to_string() } else { list.join(", ") });
        } else {
            crate::info!("gpu: front-end threads on logical CPUs {m:#x} (last-level caches over CPUs {}; `tune cp_cpus 0` for all)", list.join(", "));
        }
        m
    })
}

/// The logical CPUs `guest_cpus` AUTO stands for: the process's CPUs
/// outside the front end's (`cp_cpus`, AUTO resolved), when the front end
/// has a CPU mask of its own and at least 8 logical CPUs are left; 0 (all)
/// otherwise. Logged once.
pub fn auto_guest_cpus() -> u64 {
    static MASK: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MASK.get_or_init(|| {
        let front = match super::tune::cp_cpus() {
            CPUS_AUTO => match hybrid_front() {
                0 => auto_cpus(),
                h => h,
            },
            m => m,
        };
        // (Off the graphics command processor's own core, `own_core`.)
        let m = off_own_core(guest_from(front, process_mask()), own_core());
        if m == 0 {
            crate::info!("guest threads on all logical CPUs (the front end has {front:#x}; `tune guest_cpus` sets a mask)");
        } else {
            crate::info!("guest threads on logical CPUs {m:#x}, beside the front end's {front:#x} (`tune guest_cpus 0` for all)");
        }
        m
    })
}

/// The title's CPUs beside the front end's `front` within `process`
/// (`auto_guest_cpus`).
fn guest_from(front: u64, process: u64) -> u64 {
    let rest = process & !front;
    if front == 0 || rest.count_ones() < 8 {
        0
    } else {
        rest
    }
}

/// The CPU masks of the physical cores in processor group 0
/// (SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX records of RelationProcessorCore:
/// PROCESSOR_RELATIONSHIP from 8, EfficiencyClass at 9, GroupMask[0].Mask at 32, .Group at 40),
/// with their efficiency classes.
fn core_groups() -> Vec<(u64, u8)> {
    use crate::platform::os::Win32::System::SystemInformation::{GetLogicalProcessorInformationEx, RelationProcessorCore};
    let mut len = 0u32;
    unsafe { GetLogicalProcessorInformationEx(RelationProcessorCore, std::ptr::null_mut(), &mut len) };
    if len == 0 {
        return Vec::new();
    }
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    if unsafe { GetLogicalProcessorInformationEx(RelationProcessorCore, buf.as_mut_ptr() as *mut _, &mut len) } == 0 {
        return Vec::new();
    }
    let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, len as usize) };
    let u32_at = |o: usize| u32::from_le_bytes([bytes[o], bytes[o + 1], bytes[o + 2], bytes[o + 3]]);
    let mut out = Vec::new();
    let mut off = 0usize;
    while off + 8 <= bytes.len() {
        let (rel, size) = (u32_at(off), u32_at(off + 4) as usize);
        if size < 8 || off + size > bytes.len() {
            break;
        }
        if rel == RelationProcessorCore as u32 && size >= 42 {
            let mask = u64::from_le_bytes(bytes[off + 32..off + 40].try_into().unwrap());
            let group = u16::from_le_bytes([bytes[off + 40], bytes[off + 41]]);
            if group == 0 && mask != 0 {
                // (EfficiencyClass at 9: higher is faster; 0 on CPUs of one kind.)
                out.push((mask, bytes[off + 9]));
            }
        }
        off += size;
    }
    out
}

/// The process's affinity mask (processor group 0).
pub(crate) fn process_mask() -> u64 {
    use crate::platform::os::Win32::System::Threading::{GetCurrentProcess, GetProcessAffinityMask};
    let (mut process, mut system) = (0usize, 0usize);
    if unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut process, &mut system) } == 0 {
        return 0;
    }
    process as u64
}

/// The CPU masks of the level-3 caches in processor group 0, sorted by
/// their lowest CPU (SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX records:
/// Relationship at 0, Size at 4, CACHE_RELATIONSHIP from 8: Level at 8,
/// GroupMask.Mask at 40, GroupMask.Group at 48).
fn l3_groups() -> Vec<u64> {
    use crate::platform::os::Win32::System::SystemInformation::{GetLogicalProcessorInformationEx, RelationCache};
    let mut len = 0u32;
    unsafe { GetLogicalProcessorInformationEx(RelationCache, std::ptr::null_mut(), &mut len) };
    if len == 0 {
        return Vec::new();
    }
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    if unsafe { GetLogicalProcessorInformationEx(RelationCache, buf.as_mut_ptr() as *mut _, &mut len) } == 0 {
        return Vec::new();
    }
    let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, len as usize) };
    let u32_at = |o: usize| u32::from_le_bytes([bytes[o], bytes[o + 1], bytes[o + 2], bytes[o + 3]]);
    let mut out = Vec::new();
    let mut off = 0usize;
    while off + 8 <= bytes.len() {
        let (rel, size) = (u32_at(off), u32_at(off + 4) as usize);
        if size < 8 || off + size > bytes.len() {
            break;
        }
        if rel == RelationCache as u32 && size >= 50 && bytes[off + 8] == 3 {
            let mask = u64::from_le_bytes(bytes[off + 40..off + 48].try_into().unwrap());
            let group = u16::from_le_bytes([bytes[off + 48], bytes[off + 49]]);
            if group == 0 && mask != 0 {
                out.push(mask);
            }
        }
        off += size;
    }
    out.sort_by_key(|m| m.trailing_zeros());
    out.dedup();
    out
}

/// The front end's CPUs from the last-level-cache groups (see `auto_cpus`).
fn choose(groups: &[u64], process: u64) -> u64 {
    let groups: Vec<u64> = groups.iter().map(|g| g & process).filter(|&g| g != 0).collect();
    if groups.len() < 2 {
        return 0;
    }
    let want = 12.min(process.count_ones() / 2).max(1);
    let mut mask = 0u64;
    for g in &groups {
        mask |= g;
        if mask.count_ones() >= want {
            break;
        }
    }
    if mask == process {
        0
    } else {
        mask
    }
}

#[cfg(test)]
mod tests {
    use super::{choose, guest_from, own_core_of};

    #[test]
    fn the_graphics_cp_core() {
        // i9-14900KF: 8 P-cores with SMT (class 1), 16 E-cores (class 0): the last P-core.
        let mut raptor: Vec<(u64, u8)> = (0..8).map(|i| (0x3u64 << (2 * i), 1)).collect();
        raptor.extend((16..32).map(|i| (1u64 << i, 0)));
        assert_eq!(own_core_of(&raptor, 0xFFFF_FFFF, false), 0xC000);
        // Its process limited to the P-cores: 8 cores, too few unless asked.
        assert_eq!(own_core_of(&raptor, 0xFFFF, false), 0);
        assert_eq!(own_core_of(&raptor, 0xFFFF, true), 0xC000);
        // Ryzen 5 9600X: 6 cores with SMT, one class: none by default.
        let zen: Vec<(u64, u8)> = (0..6).map(|i| (0x41u64 << i, 0)).collect();
        assert_eq!(own_core_of(&zen, 0xFFF, false), 0);
        assert_eq!(own_core_of(&zen, 0xFFF, true), 0x820);
        // 5950X-like, the front end's CCD of 8 cores (CPUs 0-15 as pairs) among 16: too few there.
        let two: Vec<(u64, u8)> = (0..16).map(|i| (0x3u64 << (2 * i), 0)).collect();
        assert_eq!(own_core_of(&two, 0xFFFF, false), 0);
        assert_eq!(own_core_of(&two, 0xFFFF_FFFF, false), 0xC000_0000);
        assert_eq!(own_core_of(&[], 0xFFFF, true), 0);
    }

    #[test]
    fn guest_cpus_beside_the_front_end() {
        // 5900X: the front end on the first CCD, the title on the second.
        assert_eq!(guest_from(0xFFF, 0xFFFFFF), 0xFFF000);
        // The front end on all CPUs: the title too.
        assert_eq!(guest_from(0, 0xFFFFFF), 0);
        // Fewer than 8 CPUs left: all.
        assert_eq!(guest_from(0xFFF, 0xFFFF), 0);
        // 7950X: two CCDs of 16.
        assert_eq!(guest_from(0xFFFF, 0xFFFF_FFFF), 0xFFFF_0000);
    }

    #[test]
    fn front_end_cpus_from_cache_groups() {
        // 5900X: two CCDs of 12 logical CPUs.
        assert_eq!(choose(&[0xFFF, 0xFFF000], 0xFFFFFF), 0xFFF);
        // One last-level cache: all CPUs.
        assert_eq!(choose(&[0xFFFF], 0xFFFF), 0);
        assert_eq!(choose(&[], 0xFFFF), 0);
        // 3900X-like: four L3 groups of 6 logical CPUs: two of them.
        assert_eq!(choose(&[0x3F, 0xFC0, 0x3F000, 0xFC0000], 0xFFFFFF), 0xFFF);
        // 7950X: two CCDs of 16: one.
        assert_eq!(choose(&[0xFFFF, 0xFFFF_0000], 0xFFFF_FFFF), 0xFFFF);
        // Two small groups that together are every CPU: all.
        assert_eq!(choose(&[0xF, 0xF0], 0xFF), 0xF);
        assert_eq!(choose(&[0x3, 0xC], 0xF), 0x3);
        // A process mask limits the groups.
        assert_eq!(choose(&[0xFFF, 0xFFF000], 0xFFF), 0);
    }
}
