// Linux startup for the shared loader, HLE and renderer. SDL stays on the main thread.
static PATHS: std::sync::OnceLock<dsconfig::paths::Paths> = std::sync::OnceLock::new();
pub fn paths() -> &'static dsconfig::paths::Paths { PATHS.get().expect("paths initialized") }

static RUN_DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
pub fn run_dir() -> Option<&'static std::path::Path> { RUN_DIR.get().map(|p| p.as_path()) }

fn utc_stamp() -> String { dsconfig::utc_stamp() }

/// The host heap: mimalloc, as on Windows (`heap`), or glibc's with `DS_ALLOC=system` (decided
/// at the process's first allocation). On glibc's, malloc, free and realloc took ~4% of the
/// graphics command processor's samples at a Boletarian Palace save (P69, 2026-12-02). Its
/// arenas are placed by the kernel, above the guest range (`mem::GUEST_BASE`..`GUEST_END`,
/// reserved only once `run` has started): `.cargo/config.toml` builds it without the hint
/// addresses it would otherwise give them inside that range (2-6 TiB).
mod host_heap {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::{AtomicU8, Ordering};

    pub struct HostAlloc;

    /// 0: not decided; 1: mimalloc; 2: glibc's.
    static MODE: AtomicU8 = AtomicU8::new(0);

    #[inline]
    fn mode() -> u8 {
        match MODE.load(Ordering::Relaxed) {
            0 => decide(),
            m => m,
        }
    }

    /// (Threads deciding at once read the same environment: no lock. `getenv` allocates
    /// nothing.)
    #[cold]
    fn decide() -> u8 {
        let v = unsafe { libc::getenv(c"DS_ALLOC".as_ptr()) };
        let system = !v.is_null() && unsafe { std::ffi::CStr::from_ptr(v) }.to_bytes() == b"system";
        let m = if system { 2 } else { 1 };
        MODE.store(m, Ordering::Relaxed);
        m
    }

    /// Which heap is in use (the bootstrap line).
    pub fn name() -> &'static str {
        if mode() == 2 { "glibc (DS_ALLOC=system)" } else { "mimalloc" }
    }

    unsafe impl GlobalAlloc for HostAlloc {
        #[inline]
        unsafe fn alloc(&self, l: Layout) -> *mut u8 {
            let p = unsafe { if mode() == 2 { System.alloc(l) } else { mimalloc::MiMalloc.alloc(l) } };
            if crate::heapsites::tracked(l.size()) {
                crate::heapsites::note_alloc(p, l.size());
            }
            p
        }

        #[inline]
        unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
            let p = unsafe { if mode() == 2 { System.alloc_zeroed(l) } else { mimalloc::MiMalloc.alloc_zeroed(l) } };
            if crate::heapsites::tracked(l.size()) {
                crate::heapsites::note_alloc(p, l.size());
            }
            p
        }

        #[inline]
        unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
            if crate::heapsites::tracked(l.size()) {
                crate::heapsites::note_free(p);
            }
            unsafe { if mode() == 2 { System.dealloc(p, l) } else { mimalloc::MiMalloc.dealloc(p, l) } }
        }

        #[inline]
        unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
            if crate::heapsites::tracked(l.size()) {
                crate::heapsites::note_free(p);
            }
            let q = unsafe { if mode() == 2 { System.realloc(p, l, n) } else { mimalloc::MiMalloc.realloc(p, l, n) } };
            if crate::heapsites::tracked(n) {
                crate::heapsites::note_alloc(q, n);
            }
            q
        }
    }
}

#[global_allocator]
static ALLOCATOR: host_heap::HostAlloc = host_heap::HostAlloc;

const EXIT_CPU: u32 = 8;
fn player_error(message: &str) { eprintln!("{message}"); }
fn shutdown(code: i32) -> ! {
    crate::bench::save_on_exit();
    control::rpc::stop();
    gpu::framegen::stop_presenter();
    platform::present_timing::end("exit");
    hle::libs::videoout::wait_shots();
    platform::stalls::flush();
    info!("{}", platform::sparse::status());
    hle::libs::savedata::flush_on_exit();
    gpu::shutdown();
    gpu::pcache::clear_crash_suspects();
    ::native::store::clear_crash_suspects();
    gpu::precompile::exact_flush();
    gpu::pipeuse::flush_on_exit();
    gpu::trcache::flush();
    if let Some(dir) = run_dir() { let _ = std::fs::write(dir.join("pipeline-reuse.json"), gpu::pcache::reuse_report().to_string()); }
    info!("Linux shutdown complete: status {code}; process-lifetime workers end together");
    // A profile-instrumented build (`-Cprofile-generate` with `--cfg dsport_pgo_gen`) writes its
    // counters here: `_exit` below skips the profile runtime's exit hook.
    #[cfg(dsport_pgo_gen)]
    unsafe {
        unsafe extern "C" {
            fn __llvm_profile_write_file() -> i32;
        }
        let r = __llvm_profile_write_file();
        info!("profile counters written (status {r})");
    }
    log::flush();
    // Guest, Vulkan and SDL workers have process lifetime. libc exit runs DSO finalizers
    // concurrently with those workers (the relay faulted on a worker during that teardown).
    // Do not unload their code/data underneath them. Persist explicitly above, then exit_group.
    unsafe { libc::_exit(code) }
}
fn fatal_exit(code: u32, why: &str) -> ! {
    error!("{why}; exit {code:#x}");
    crate::bench::save_on_exit();
    log::flush();
    unsafe { libc::_exit((code & 255) as i32) };
}

/// `DS_THP_DISABLE=1`: 1 when transparent huge pages were turned off for the process, 2 when
/// the kernel refused.
static THP_DISABLED: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// `DS_HUGE_TEXT` (default with AMD graphics only, `0` off; P721 hg21 set on the Steam machine,
/// three rotated rounds, 2026-12-09: 59.53 fps / 1% low 52.57 against 59.37 / 50.87 without,
/// flips 600-900 17.12 ms against 17.17; instruction-TLB misses at L1 2.03 -> 0.58 a thousand
/// instructions, page walks for fetches 0.145 -> 0.082): the program's code (its executable mapping's whole 2 MiB pages,
/// ~12 of its ~14 MiB) copied at startup into anonymous memory on 2 MiB pages and moved over
/// the file's mapping at the same addresses (`mremap`), so instruction fetches walk one TLB
/// entry per 2 MiB instead of per 4 KiB (THP is `madvise` on the Steam machine: the file's
/// pages stay 4 KiB). `DS_HUGE_BSS` (default and measured with it; L1 data-TLB misses 3.59 ->
/// 3.25 a thousand instructions, walks level): the zero-filled statics (the span tables the
/// recorders look up per draw, `exec::INFLIGHT_SPAN` and the like) marked `MADV_HUGEPAGE`
/// before first use. What was done: `HUGE_NOTE`, logged once at the first heartbeat.
static HUGE_NOTE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

mod hugepages {
    const HP: usize = 2 << 20;
    const MADV_COLLAPSE: i32 = 25;

    /// Whether the machine's graphics are AMD's only (a DRM card of vendor 0x1002, none of
    /// NVIDIA's 0x10de), read before Vulkan is up: the switches' default.
    pub fn amd_only() -> bool {
        let Ok(dir) = std::fs::read_dir("/sys/class/drm") else { return false };
        let (mut amd, mut nvidia) = (false, false);
        for e in dir.flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            if !name.starts_with("card") || name.contains('-') {
                continue;
            }
            match std::fs::read_to_string(e.path().join("device/vendor")).map(|v| v.trim().to_ascii_lowercase()).as_deref() {
                Ok("0x1002") => amd = true,
                Ok("0x10de") => nvidia = true,
                _ => {}
            }
        }
        amd && !nvidia
    }

    /// A switch's value: `1` on, `0` off, unset: `default`.
    pub fn on(name: &str, default: bool) -> bool {
        match std::env::var(name).as_deref() {
            Ok("1") => true,
            Ok("0") => false,
            _ => default,
        }
    }

    /// The executable's mappings in /proc/self/maps: (start, end, perms) of each.
    fn exe_maps() -> Result<(String, Vec<(usize, usize, String, String)>), String> {
        let maps = std::fs::read_to_string("/proc/self/maps").map_err(|e| format!("no maps ({e})"))?;
        let mut v = Vec::new();
        for l in maps.lines() {
            let mut f = l.split_whitespace();
            let (Some(range), Some(perms)) = (f.next(), f.next()) else { continue };
            let path = l.split_whitespace().nth(5).unwrap_or("").to_string();
            let Some((a, b)) = range.split_once('-') else { continue };
            let (Ok(a), Ok(b)) = (usize::from_str_radix(a, 16), usize::from_str_radix(b, 16)) else { continue };
            v.push((a, b, perms.to_string(), path));
        }
        let exe = std::fs::read_link("/proc/self/exe").map_err(|e| format!("no exe path ({e})"))?;
        Ok((exe.to_string_lossy().into_owned(), v))
    }

    /// AnonHugePages (KiB) of the mapping starting at `start` (/proc/self/smaps).
    fn anon_huge_kb(start: usize) -> u64 {
        let Ok(s) = std::fs::read_to_string("/proc/self/smaps") else { return 0 };
        let head = format!("{start:x}-");
        let mut inside = false;
        for l in s.lines() {
            if l.split_whitespace().next().is_some_and(|w| w.contains('-') && w.chars().all(|c| c.is_ascii_hexdigit() || c == '-')) {
                inside = l.starts_with(&head);
                continue;
            }
            if inside {
                if let Some(r) = l.strip_prefix("AnonHugePages:") {
                    return r.trim().trim_end_matches("kB").trim().parse().unwrap_or(0);
                }
            }
        }
        0
    }

    /// `DS_HUGE_TEXT`: see `HUGE_NOTE`.
    pub fn text() -> String {
        let (exe, maps) = match exe_maps() {
            Ok(m) => m,
            Err(e) => return e,
        };
        let Some((lo, hi)) = maps.iter().find(|m| m.2.starts_with("r-x") && m.3 == exe).map(|m| (m.0, m.1)) else {
            return "code: no executable mapping found".into();
        };
        let start = lo.next_multiple_of(HP);
        let end = hi & !(HP - 1);
        if end <= start {
            return format!("code {lo:#x}-{hi:#x}: no whole 2 MiB page");
        }
        let len = end - start;
        unsafe {
            let raw = libc::mmap(std::ptr::null_mut(), len + HP, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS, -1, 0);
            if raw == libc::MAP_FAILED {
                return format!("code: mmap failed ({})", std::io::Error::last_os_error());
            }
            let r0 = raw as usize;
            let a = r0.next_multiple_of(HP);
            if a > r0 {
                libc::munmap(raw, a - r0);
            }
            if r0 + len + HP > a + len {
                libc::munmap((a + len) as *mut libc::c_void, r0 + len + HP - (a + len));
            }
            libc::madvise(a as *mut libc::c_void, len, libc::MADV_HUGEPAGE);
            std::ptr::copy_nonoverlapping(start as *const u8, a as *mut u8, len);
            let collapse = libc::madvise(a as *mut libc::c_void, len, MADV_COLLAPSE);
            if libc::mprotect(a as *mut libc::c_void, len, libc::PROT_READ | libc::PROT_EXEC) != 0 {
                let e = std::io::Error::last_os_error();
                libc::munmap(a as *mut libc::c_void, len);
                return format!("code: mprotect failed ({e})");
            }
            let m = libc::mremap(a as *mut libc::c_void, len, len, libc::MREMAP_MAYMOVE | libc::MREMAP_FIXED, start as *mut libc::c_void);
            if m == libc::MAP_FAILED {
                let e = std::io::Error::last_os_error();
                libc::munmap(a as *mut libc::c_void, len);
                return format!("code: mremap failed ({e})");
            }
            format!("code {lo:#x}-{hi:#x}: {} MiB at {start:#x} moved, {} MiB of it on 2 MiB pages (collapse {})", len >> 20, anon_huge_kb(start) >> 10, if collapse == 0 { "ok".to_string() } else { std::io::Error::last_os_error().to_string() })
        }
    }

    /// `DS_HUGE_BSS`: the executable's zero-filled statics (the anonymous mapping right after
    /// its last file mapping) marked `MADV_HUGEPAGE`.
    pub fn bss() -> String {
        let (exe, maps) = match exe_maps() {
            Ok(m) => m,
            Err(e) => return e,
        };
        let Some(k) = maps.iter().rposition(|m| m.3 == exe) else { return "statics: no file mapping found".into() };
        let Some((lo, hi, perms, path)) = maps.get(k + 1).map(|m| (m.0, m.1, m.2.as_str(), m.3.as_str())) else { return "statics: nothing after the file".into() };
        if !path.is_empty() || !perms.starts_with("rw") || lo != maps[k].1 {
            return format!("statics: the mapping after the file is not anonymous ({lo:#x}-{hi:#x} {perms} {path})");
        }
        let r = unsafe { libc::madvise(lo as *mut libc::c_void, hi - lo, libc::MADV_HUGEPAGE) };
        format!("statics {lo:#x}-{hi:#x} ({} MiB): MADV_HUGEPAGE {}", (hi - lo) >> 20, if r == 0 { "ok".to_string() } else { std::io::Error::last_os_error().to_string() })
    }
}

/// The kernel's page migration and compaction counters (`/proc/vmstat`) and free memory, for
/// the heartbeat: threads that wait on a page being migrated stall behind the mmap lock.
fn vmstat_line() -> Option<String> {
    let v = std::fs::read_to_string("/proc/vmstat").ok()?;
    let get = |k: &str| v.lines().find_map(|l| l.strip_prefix(k).and_then(|r| r.strip_prefix(' ')).and_then(|n| n.trim().parse::<u64>().ok())).unwrap_or(0);
    let m = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kb = |k: &str| m.lines().find_map(|l| l.strip_prefix(k).map(|r| r.trim().trim_end_matches(" kB").trim().parse::<u64>().unwrap_or(0))).unwrap_or(0);
    Some(format!("compact_stall={} compact_daemon_migrate_scanned={} pgmigrate_success={} pgmigrate_fail={} thp_fault_alloc={} thp_collapse_alloc={} mem_free_mib={} mem_available_mib={}",
        get("compact_stall"), get("compact_daemon_migrate_scanned"), get("pgmigrate_success"), get("pgmigrate_fail"), get("thp_fault_alloc"), get("thp_collapse_alloc"), kb("MemFree:") / 1024, kb("MemAvailable:") / 1024))
}

fn main() {
    // Before any thread is pinned: the process's CPUs (`os::launch_cpu_mask`).
    crate::platform::os::launch_cpu_mask();
    // (Opt-in: the code and statics on 2 MiB pages: `HUGE_NOTE`.)
    {
        let mut notes = Vec::new();
        // (Default with AMD graphics: `hugepages::on`.)
        let amd = hugepages::amd_only();
        if hugepages::on("DS_HUGE_TEXT", amd) {
            notes.push(hugepages::text());
        }
        if hugepages::on("DS_HUGE_BSS", amd) {
            notes.push(hugepages::bss());
        }
        if !notes.is_empty() {
            let _ = HUGE_NOTE.set(notes.join("; "));
        }
    }
    // `DS_THP_DISABLE=1`: no transparent huge pages for this process, so khugepaged does not
    // collapse (migrate) the title's pages under it while it runs (threads then wait on the
    // pages' migration entries behind the mmap lock).
    if std::env::var("DS_THP_DISABLE").as_deref() == Ok("1") {
        let r = unsafe { libc::prctl(libc::PR_SET_THP_DISABLE, 1, 0, 0, 0) };
        THP_DISABLED.store(if r == 0 { 1 } else { 2 }, std::sync::atomic::Ordering::Relaxed);
    }
    if let Err(e) = run() {
        eprintln!("Linux bootstrap: {e}");
        log::flush();
        std::process::exit(1);
    }
}

/// The settings the Linux build was measured with on AMD graphics: the steady 60 fps at 1080p
/// with the Low preset (a Ryzen 5 9600X with a Radeon RX 9060 XT, RADV; docs/technical/switches.md
/// says what each does, docs/technical/changes.md what it measured). `apply_linux_amd_defaults` sets each one the
/// environment and the player's diagnostics.txt leave unset.
const LINUX_AMD_DEFAULTS: &[(&str, &str)] = &[
    // Translation: wave64 compute programs as native 64-lane subgroups.
    ("DS_SG64", "1"),
    // Draws whose indirect records GPU work still writes read them on the GPU (indexed and not),
    // and a parallel run's planning leaves such records to the GPU instead of waiting for them.
    ("DS_GPU_MDI", "1"),
    ("DS_GPU_DI", "1"),
    ("DS_GPU_DII", "1"),
    // The graphics command processor's waits: a label an unfinished batch promises is taken from
    // the promise; held batches bind storage images from the memo instead of stopping.
    ("DS_PROMISE_FIRST", "1"),
    ("DS_HELD_STORAGE", "1"),
    // Parallel recording: chunk i to worker i, waiters woken directly, workers warmed at thread
    // start, queue 0x20 recorded serially, batch recording deferred (`tune record_defer`).
    ("DS_PAR_AFFINE", "1"),
    ("DS_PAR_WAKE", "1"),
    ("DS_WORKER_WARM", "1"),
    ("DS_PAR_COMPUTE_SERIAL", "20"),
    ("DS_RECORD_DEFER", "1"),
    // Front end 2: the copy-kernel log in a lock-free ring, checks without shared cache lines.
    ("DS_COPY_RING", "1"),
    ("DS_FE2_LEAN", "15"),
    // Scheduling: a 200 us time slice for the command processors. (The title's idle job workers
    // woken by job starts, `DS_JOB_KICK`: `jobidle::set_kick_default`, from `gpu::vk`.)
    ("DS_FE_SLICE_US", "200"),
    // Memory: guest mapping pieces rejoined in 2 MiB blocks; image slabs' holes not counted used.
    ("DS_VMA_REJOIN", "1"),
    ("DS_SLAB_EVICT", "0"),
    // Presentation: frames presented from a compute queue, paced by the display's refreshes while
    // Detail Distance is Short (`displayclock`).
    ("DS_PRESENT_COMPUTE", "1"),
    ("DS_LINUX_VBLANK_CLOCK", "2"),
];

/// `LINUX_AMD_DEFAULTS` set where the environment (or the player's diagnostics.txt, applied
/// before) has no value. What it set, for the log.
fn apply_linux_amd_defaults() -> Vec<String> {
    let mut set = Vec::new();
    for &(k, v) in LINUX_AMD_DEFAULTS {
        if std::env::var_os(k).is_none() {
            // SAFETY: at the start of `run`, before any thread of ours, as `apply_diagnostics`.
            unsafe { std::env::set_var(k, v) };
            set.push(format!("{k}={v}"));
        }
    }
    set
}

fn run() -> Result<(), String> {
    use std::os::fd::AsRawFd;
    use std::path::PathBuf;
    let diagnostics = apply_diagnostics();
    let amd_defaults = if hugepages::amd_only() { apply_linux_amd_defaults() } else { Vec::new() };
    let mut args = std::env::args_os().skip(1);
    let mut app = std::env::var_os("DS_GAME_DIR").map(PathBuf::from);
    let mut scatter_check = None;
    let mut load_only = false;
    let mut native_prepare = false;
    let mut headless = false;
    let mut offscreen = false;
    let mut run_seconds = None;
    let mut platform_check = false;
    let mut audio_check = false;
    let mut write_watch_check = false;
    let mut relay = false;
    let mut relay_continue = false;
    let mut precompile = None;
    let mut prepare = None;
    let mut prepare_seconds = None;
    let mut prepare_stage = None;
    let mut prepare_root = None;
    let mut prepare_threads = 4usize;
    let mut prepare_chunk = None;
    let mut progress = None;
    let mut pb_check = None;
    let mut control_file: Option<PathBuf> = None;
    let mut rpc_path = std::env::var_os("DS_LINUX_RPC").filter(|v| !v.is_empty()).map(PathBuf::from);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--scatter-check") => scatter_check = Some((PathBuf::from(args.next().ok_or("--scatter-check needs a fixture directory")?), PathBuf::from(args.next().ok_or("--scatter-check needs an output directory")?))),
            Some("--app") => app = Some(PathBuf::from(args.next().ok_or("--app needs a game folder")?)),
            Some("--precompile-all") => precompile = Some(args.next().and_then(|s| s.to_str().and_then(|s| s.parse::<u32>().ok())).filter(|&n| n > 0 && n <= 64).ok_or("--precompile-all needs 1..64 compiler threads")?),
            Some("--prepare-shaders") => prepare = Some(args.next().and_then(|s| s.to_str().and_then(|s| s.parse::<u32>().ok())).filter(|&n| n > 0 && n <= 64).ok_or("--prepare-shaders needs 1..64 compiler threads")?),
            Some("--prepare-seconds") => prepare_seconds = Some(args.next().and_then(|s| s.to_str().and_then(|s| s.parse::<u64>().ok())).filter(|&n| n > 0 && n <= 86400).ok_or("--prepare-seconds needs 1..86400")?),
            Some("--prepare-play") => prepare_stage = Some(args.next().and_then(|s| s.to_str().and_then(prepplay::Stage::parse)).ok_or("--prepare-play needs newgame or tour")?),
            Some("--prepare-root") => prepare_root = Some(PathBuf::from(args.next().ok_or("--prepare-root needs a directory")?)),
            Some("--prepare-threads") => prepare_threads = args.next().and_then(|s| s.to_str().and_then(|s| s.parse::<usize>().ok())).filter(|&n| n > 0 && n <= 64).ok_or("--prepare-threads needs 1..64")?,
            Some("--prepare-chunk") => {
                let t = args.next().ok_or("--prepare-chunk needs i/n")?.to_string_lossy().into_owned();
                let (i, n) = t.split_once('/').ok_or("--prepare-chunk needs i/n")?;
                let (i, n) = (i.parse::<usize>().map_err(|e| e.to_string())?, n.parse::<usize>().map_err(|e| e.to_string())?);
                if i == 0 || i > n || n > 64 { return Err("invalid preparation chunk".into()); }
                prepare_chunk = Some((i, n));
            }
            Some("--progress") => progress = Some(PathBuf::from(args.next().ok_or("--progress needs a file")?)),
            Some("--pb-check") => {
                let p = args.next().ok_or("--pb-check needs write/read/probe")?.to_string_lossy().into_owned();
                if !["write", "read", "probe"].contains(&p.as_str()) { return Err("--pb-check needs write/read/probe".into()); }
                pb_check = Some(p);
            }
            Some("--control") => control_file = Some(PathBuf::from(args.next().ok_or("--control needs a file")?)),
            Some("--rpc") => rpc_path = Some(PathBuf::from(args.next().ok_or("--rpc needs a socket path")?)),
            Some("--relay-newgame") => relay = true,
            Some("--relay-continue") => { relay = true; relay_continue = true; },
            Some("--native-prepare") => native_prepare = true,
            Some("--headless") => headless = true,
            Some("--offscreen") => offscreen = true,
            Some("--run-seconds") => {
                let value = args.next().and_then(|s| s.to_str().and_then(|s| s.parse::<u64>().ok())).filter(|&n| n > 0 && n <= 3600).ok_or("--run-seconds needs 1..3600")?;
                run_seconds = Some(value);
            }
            Some("--platform-check") => platform_check = true,
            Some("--audio-check") => audio_check = true,
            Some("--write-watch-check") => write_watch_check = true,
            Some("--load-only") => load_only = true,
            Some("--help" | "-h") => {
                println!("dsport --app <game-folder> [--offscreen | --headless] [--load-only]\n--offscreen renders and captures game flips without a visible window, swapchain or audio.\n--headless disables GPU execution and audio. Set DSPORT_HOME outside the game tree.\n--run-seconds N bounds execution; --relay-newgame enables isolated self-play; --relay-continue loads its existing saves.\n--prepare-shaders N resumes isolated new-game, compute preparation and the full shared level tour.\n--prepare-seconds N bounds that invocation (default14400); rerun to resume interrupted work.\n--pb-check write|read|probe checks cross-process pipeline store reuse.\n--precompile-all N compiles known shader specs without self-play.\n--platform-check tests a hidden SDL/Vulkan surface; --audio-check queues silence.\n--write-watch-check exercises exact CPU dirty tracking without a GPU.\n--scatter-check <local-fixture> <output-dir> runs only the isolated fog shader diagnostic.\n--control <file> runs the control lines appended to the file; --rpc <socket> (or DS_LINUX_RPC) serves them and queries as JSON-RPC 2.0 (docs/linux-control.md).");
                return Ok(());
            }
            _ => return Err(format!("unknown argument {}", arg.to_string_lossy())),
        }
    }
    // Hitch diagnostics can run during mapping/unmapping even in CPU-only modes.
    // Publish the clock before any mapping, signal service or GPU worker exists.
    hle::kernel::time::init();
    if let Some(threads) = prepare {
        if headless || load_only || relay || precompile.is_some() || platform_check || audio_check || write_watch_check || scatter_check.is_some() || run_seconds.is_some() || prepare_stage.is_some() || pb_check.is_some() {
            return Err("--prepare-shaders accepts --app and optional --offscreen only; its children have built-in deadlines".into());
        }
        let code = platform::prepare::run(&app.ok_or("--app <game-folder> is required")?, threads, prepare_seconds.unwrap_or(14400))?;
        std::process::exit(code);
    }
    // (The native renderer's switches, `DS_RENDERER=native`; its preparation runs with them, as
    // play does, so its exact write-back marks are play's.)
    if native_prepare && std::env::var_os("DS_RENDERER").is_none() {
        unsafe { std::env::set_var("DS_RENDERER", "native") };
    }
    unsafe { apply_renderer_defaults() };
    info!("{}", renderer_line());
    if prepare_seconds.is_some() { return Err("--prepare-seconds requires --prepare-shaders".into()); }
    if prepare_stage.is_none() && (prepare_root.is_some() || prepare_chunk.is_some() || (progress.is_some() && !native_prepare)) { return Err("internal preparation arguments require --prepare-play".into()); }
    if prepare_stage.is_some() && (headless || load_only || relay || precompile.is_some() || pb_check.is_some() || !offscreen) { return Err("--prepare-play needs its isolated --offscreen child".into()); }
    if let Some((input, output)) = scatter_check {
        if let Some(app) = &app {
            let game = dsconfig::game::check(app).map_err(|e| e.to_string())?;
            platform::files::protect_game(&game.app).map_err(|e| e.to_string())?;
        }
        gpu::scatter_check::run(&input, &output)?;
        return Ok(());
    }
    if platform_check {
        let mut frontend = platform::frontend::Frontend::new(true)?;
        println!("SDL hidden window and Vulkan surface created");
        println!("SDL/Vulkan surface supports: {:?}", frontend.present_devices()?);
        frontend.poll();
        return Ok(());
    }
    if write_watch_check { platform::write_watch::check()?; return Ok(()); }
    if audio_check { audio::smoke_test()?; println!("SDL audio silence queue consumed"); return Ok(()); }
    if precompile.is_some() && (headless || load_only || relay) { return Err("--precompile-all requires the GPU and cannot be combined with --headless, --load-only or --relay-newgame".into()); }
    if precompile.is_some() || pb_check.is_some() { offscreen = true; }
    if offscreen && headless { return Err("--offscreen and --headless are mutually exclusive".into()); }
    if offscreen { unsafe { std::env::set_var("DS_LINUX_HIDDEN", "1"); } }
    if relay {
        if run_seconds.is_none() { return Err("--relay-newgame/--relay-continue requires --run-seconds".into()); }
        // Before any worker starts. Reuse the Windows self-play's title text and name hook.
        unsafe { std::env::set_var("DS_TEXT_HOOK", "86d2ee:r13+8*:r13+10*"); std::env::set_var("DS_IME_TEXT", "Regaliant"); }
        input::SYSTEM_OFF.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    let app = app.ok_or("--app <game-folder> is required")?;
    let game = dsconfig::game::check(&app).map_err(|e| e.to_string())?;
    platform::files::protect_game(&game.app).map_err(|e| e.to_string())?;
    game::set(game.source.clone());
    if let Some(n) = std::env::var("DS_ZAR_THREADS").ok().and_then(|v| v.parse().ok()) { dsconfig::zar::set_threads(n); }
    let paths = PATHS.get_or_init(dsconfig::paths::Paths::current);
    let cache = platform::files::output_path(&paths.cache, &[&game.app]).map_err(|e| e.to_string())?;
    let user = platform::files::output_path(&paths.user, &[&game.app]).map_err(|e| e.to_string())?;
    let shader_path = std::env::var_os("DS_LINUX_SHADER_CACHE").map(PathBuf::from).unwrap_or_else(|| paths.shaders());
    let shaders = platform::files::output_path(&shader_path, &[&game.app]).map_err(|e| e.to_string())?;
    for output in [&cache, &user, &shaders] { platform::files::validate_output_tree(output).map_err(|e| e.to_string())?; }
    platform::files::configure_driver_cache(&cache)?;
    for key in ["DS_SPV_DUMP", "DS_DUMP_DIR"] {
        if let Some(value) = std::env::var_os(key) {
            let path = std::path::absolute(value).map_err(|e| e.to_string())?;
            platform::files::validate_output_tree(&path).map_err(|e| format!("{key}: {e}"))?;
        }
    }
    if prepare_stage.is_some() {
        platform::prepare::validate_child(prepare_root.as_deref().ok_or("missing --prepare-root")?, paths)?;
    }
    let run_dir = cache.join("linux-runs").join(format!("{}-{}", dsconfig::utc_stamp(), std::process::id()));
    let run_dir = platform::files::output_path(&run_dir, &[&game.app]).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&run_dir).map_err(|e| e.to_string())?;
    // Environment-backed setup must precede log::init, which starts a flush thread.
    // Section-backed guest memory is memfd-shared, which only NVIDIA's driver imports as host
    // memory; amdgpu userptr (RADV) takes anonymous private pages alone, and checks them again
    // at every submission. Without an NVIDIA card sections are backed by driver-owned dma-buf
    // memory instead (`platform::dmabuf`, imported without userptr); failing that, the mixed
    // private range with the kernel write watch keeping it importable.
    let nvidia = nvidia_present();
    if !nvidia && std::env::var_os("DS_LINUX_DMABUF").is_none() { unsafe { std::env::set_var("DS_LINUX_DMABUF", "1"); } }
    let dmabuf = std::env::var("DS_LINUX_DMABUF").ok().as_deref() == Some("1") && platform::dmabuf::ready().is_ok();
    if !dmabuf { unsafe { std::env::set_var("DS_LINUX_DMABUF", "0"); } }
    let sections_default = nvidia || dmabuf;
    if std::env::var_os("DS_SECTIONS").is_none() { unsafe { std::env::set_var("DS_SECTIONS", if sections_default { "1" } else { "0" }); } }
    // (The native renderer's imports of guest memory, `native_rt::imports`, are host-pointer
    // imports of that memfd-shared memory: without an NVIDIA card the driver refuses every one,
    // and RADV (Mesa 26.2.7, an RX 9060 XT, 2026-12-14) then ends the process in its own clean-up,
    // a null read in radv_alloc_memory, in the first seconds of play. There they are refused before
    // the driver is asked, as `DS_NATIVE_IMPORT_FAIL=1`: 17-19 fps where main's renderer holds 60
    // on the same walk (P809 17.4); with the imports off altogether, `DS_NATIVE_ALONE_IMPORTS=0`, 8-9 fps.)
    if !nvidia && std::env::var_os("DS_NATIVE_IMPORT_FAIL").is_none() { unsafe { std::env::set_var("DS_NATIVE_IMPORT_FAIL", "1"); } }
    // (The native renderer's preparation, `native_rt::libprep`: its own device, main's renderer
    // never started.)
    if native_prepare { headless = true; }
    if headless || load_only { unsafe { std::env::set_var("DS_GPU", "0"); } }
    else { gpu::exec::default_on(); }
    audio::SPATIAL.store(0, std::sync::atomic::Ordering::Relaxed);
    audio::SILENT.store(headless || offscreen || load_only, std::sync::atomic::Ordering::Relaxed);
    if let Some(stage) = prepare_stage {
        let root = prepare_root.as_ref().unwrap();
        let name = if stage == prepplay::Stage::NewGame { "newgame".into() } else { format!("tour-{}", prepare_chunk.ok_or("tour needs --prepare-chunk")?.0) };
        let expected = root.join(format!("{name}.progress"));
        if progress.as_ref() != Some(&expected) { return Err("preparation progress must stay in its owned directory".into()); }
        prepplay::setup_linux(stage, paths, &shaders, expected, prepare_threads, prepare_chunk)?;
    }
    log::init(&run_dir.join("dsport.log")).map_err(|e| e.to_string())?;
    RUN_DIR.set(run_dir.clone()).ok();
    std::fs::write(cache.join("active-pid"), format!("{}\n", std::process::id())).map_err(|e| e.to_string())?;
    log::set_thread_name("linux-bootstrap");
    info!("Regaliant Linux native bootstrap; game {} {}; read-only {}; host heap {}", game.id, game.version, game.app.display(), host_heap::name());
    info!("output: {}; user data: {}", run_dir.display(), user.display());
    info!("Linux shared renderer: offscreen={offscreen} headless={headless} load_only={load_only}");
    info!(
        "guest memory: DS_SECTIONS={} (default {}: NVIDIA card {}); sections: {}; MEM_WRITE_WATCH: {}",
        std::env::var("DS_SECTIONS").unwrap_or_default(),
        if sections_default { 1 } else { 0 },
        if nvidia { "present" } else { "absent" },
        platform::dmabuf::describe(),
        platform::kww::describe()
    );
    std::panic::set_hook(Box::new(|p| {
        eprintln!("FATAL Linux runtime panic: {p}\n{}", std::backtrace::Backtrace::force_capture());
        // A panic in the fault service must not strand a faulting guest forever.
        unsafe { libc::_exit(101) };
    }));
    if !diagnostics.is_empty() { info!("diagnostics.txt: {}", diagnostics.join(", ")); }
    if !amd_defaults.is_empty() { info!("AMD graphics: the measured Linux defaults {}", amd_defaults.join(" ")); }
    let hash = dsconfig::game::executable_hash(&game).map_err(|e| e.to_string())?;
    info!("decrypted eboot SHA-256 {hash}; tested fingerprint match {}", hash == dsconfig::game::TESTED_EBOOT);
    cpucheck::check();
    mem::reserve_guest_range()?;
    gpu::resident::init_linux_faults();
    // (`DS_HEAP_SITES`: the host heap census, as on Windows.)
    heapsites::start();
    hosted::init();
    tls::init_slot()?;
    let crash = std::fs::OpenOptions::new().create(true).append(true).open(run_dir.join("crash.log")).map_err(|e| e.to_string())?;
    let _signal_stack = platform::signals::SignalStack::new().map_err(|e| e.to_string())?;
    platform::signals::install(crash.as_raw_fd()).map_err(|e| e.to_string())?;
    let runtime = paths.runtime();
    for name in ["temp0", "data", "download0", "devlog", "devlog/logs"] {
        platform::files::output_path(&runtime.join(name), &[&game.app]).map_err(|e| e.to_string())?;
    }
    boot::mount_filesystems(&game.source, &runtime);
    let trophies = platform::files::output_path(&user.join("achievements.json"), &[&game.app]).map_err(|e| e.to_string())?;
    achievements::init(&game.source, trophies, "en-GB");
    input::init(&paths.controls_file());
    display::init(paths.display_file());
    if !headless && !offscreen && !load_only {
        if let Err(e) = audio::initialize() { warn!("audio initialization: {e}; paced null output will be used"); }
    }

    pcsettings::init(paths.settings_file(), false);
    hle::libs::savedata::init(pcsettings::saves::start(paths, &game.id));

    if pb_check.as_deref() == Some("probe") { gpu::pcache::set_read_only(); }
    // DS_PIPELINE_DIR=<directory name under the shader cache>: another pipeline store, as on
    // Windows. A driver switch that changes the compiled code (RADV_PERFTEST=gewave32,
    // RADV_DEBUG=nonggc) needs one: the default store's binaries replay the default code.
    let pipe_dir = std::env::var("DS_PIPELINE_DIR").ok().filter(|d| !d.is_empty() && d.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    gpu::pcache::set_dir(shaders.join(pipe_dir.as_deref().unwrap_or("pipelines")));
    gpu::trcache::set_dir(shaders.join("translations"));
    gpu::precompile::set_store(shaders.join("shader-specs.txt"));
    gpu::capture::init_from_env();
    info!("Linux whole-run recording: {}", gpu::par::whole_run());
    info!("Linux recording quick wins: tsc={} static_bind={}", gpu::record_opts::tsc(), gpu::record_opts::static_bind());
    if offscreen { gpu::tune::set("headless_present", 0); }
    if !headless && !load_only && native_rt::own() {
        // (The native renderer on its own: the SDL window alone, main's device never made; the
        // native device's instance takes SDL's surface extensions, its presenter the window.)
        if offscreen { return Err("the native renderer has no --offscreen mode on Linux".into()); }
        gpu::vk::present::init_window_only("Regaliant - Demon's Souls")?;
        let _ = ::native::gpu::WINDOW_EXTS.set(gpu::vk::window::instance_extensions()?);
        start_freeze_watch();
        gpu::particles::start(game.source.clone());
        gpu::start_profiler();
    } else if !headless && !load_only {
        // SDL instance extensions and surfaces must be obtained on this thread, before HLE
        // workers can initialize Vulkan. Offscreen flips use the same GPU image readback as
        // Windows captures; they never acquire a hidden Wayland swapchain image.
        gpu::vk::init()?;
        start_freeze_watch();
        if !offscreen { gpu::vk::present::init("Regaliant - Demon's Souls")?; }
        else {
            let c = gpu::vk::ctx();
            // Exercise the real SDL surface without creating/acquiring a swapchain. Hidden
            // Wayland windows may never receive the configure event required for acquisition.
            unsafe {
                let surface = gpu::vk::window::surface(c, 0, 0)?;
                let supported = c.surface_i.get_physical_device_surface_support(c.pdev, c.queue_family, surface);
                c.surface_i.destroy_surface(surface, None);
                info!("offscreen SDL surface: selected queue presentation support {supported:?}");
            }
            info!("offscreen rendering: swapchain disabled; DS_SCREENSHOT captures guest flips");
        }
        gpu::particles::start(game.source.clone());
        gpu::start_profiler();
    }
    if let Some(phase) = pb_check { shutdown(gpu::pcache::pb_check(&phase)); }
    if native_prepare {
        let code = native_rt::libprep::run(&game.code_dir, progress.as_deref());
        if code == 0 {
            native_rt::libprep::compact_store();
        }
        prepplay::write_health(progress.as_deref(), &prepplay::health_line("native", code));
        ::native::store::clear_crash_suspects();
        shutdown(code);
    }
    if let Some(threads) = precompile {
        gpu::pcache::background_process();
        let code = gpu::compbench::precompile_all(&game.source, threads as usize, None, Some(&shaders.join("prepared.txt")));
        shutdown(code);
    }
    let load = |name: &str, main: bool| {
        let rel = game::join(&game.code_dir, name);
        let bytes = game.source.read(&rel).map_err(|e| e.to_string())?;
        loader::load_bytes(bytes, &game.app.join(&rel), main)
    };
    let eboot = load("eboot.bin", true)?;
    let mut libs = Vec::new();
    for name in dsconfig::game::MODULES {
        libs.push(load(&format!("sce_module/{name}"), false)?);
    }
    platform::signals::modules(loader::MODULES.read().iter().map(|m| (m.base, m.base + m.size, m.name.clone())).collect());
    for m in std::iter::once(&eboot).chain(libs.iter()) {
        let stats = loader::relocate(m)?;
        info!("{}: linked {stats:?}", m.name);
        let patched = loader::finalize(m)?;
        loader::report_patch(m, &patched);
        if !patched.fs_unknown.is_empty() {
            return Err(format!("{} has {} unpatched FS instructions; refusing execution with host FS active", m.name, patched.fs_unknown.len()));
        }
    }
    let unresolved = hle::UNRESOLVED.read();
    let mut imports: Vec<_> = unresolved.iter().map(|u| format!("{} [{}] imported by {}", hle::describe_nid(&u.nid), u.lib, u.importer)).collect();
    imports.sort();
    std::fs::write(run_dir.join("unresolved.txt"), imports.join("\n") + "\n").map_err(|e| e.to_string())?;
    info!("load/link/patch complete; {} distinct unresolved function imports", imports.len());
    drop(unresolved);
    log::flush();
    if load_only { log::flush(); return Ok(()); }
    if let Some(path) = &rpc_path {
        let path = std::path::absolute(path).map_err(|e| e.to_string())?;
        let path = platform::files::output_path(&path, &[&game.app]).map_err(|e| format!("--rpc: {e}"))?;
        control::rpc::start(&path)?;
    }
    let mut control_file = control_file.map(|p| (p, 0u64));
    if let Some((p, _)) = &control_file { info!("control file: {}", p.display()); }
    if prepare_stage.is_some() { prepplay::start(); }
    if relay { prepplay::start_relay(relay_continue)?; }
    if !headless {
        std::thread::Builder::new().name("linux-gpu-diagnostics".into()).spawn(|| {
            log::set_thread_name("linux-gpu-diagnostics");
            loop {
                std::thread::sleep(std::time::Duration::from_secs(15));
                // (The native renderer on its own: main's renderer, whose counters these are,
                // never started.)
                if native_rt::own() {
                    if hosted::on() { info!("{}", hosted::status()); }
                    info!("{}", platform::write_watch::status());
                    continue;
                }
                info!("Linux GPU snapshot:\n{}\n{}\n{}\n{}\n{}", gpu::status_ex(false), gpu::track::status(), gpu::resident::status(), gpu::fe2::status(), gpu::vk::present::stats_line());
                info!("{}", gpu::resident::linux_fault_timing());
                if hosted::on() { info!("{}", hosted::status()); }
                if std::env::var_os("DS_JOB_NICE").is_some() { info!("{}", thread::nice_census()); }
                info!("{}", platform::write_watch::status());
                info!("image views clamped to their T# MIN_LOD: {}", gpu::images::VIEW_MIN_LOD_VIEWS.load(std::sync::atomic::Ordering::Relaxed));
                info!("{}", platform::sparse::status());
                info!("{}", audio::status());
                info!("attachment metadata rebindings: {}", gpu::images::METADATA_REBINDS.load(std::sync::atomic::Ordering::Relaxed));
            }
        }).map_err(|e| e.to_string())?;
    }
    // (Before the title's first thread: host threads its lowered threads start come from here.)
    thread::start_spawner();
    let (stack, name, priority) = boot::read_proc_param(&eboot);
    let stack = stack.max(16 << 20);
    let guest = thread::new_thread(&name, eboot.entry, 0, stack, priority);
    // Rust supplies a guarded host stack; guest fibers use their own guarded alternate stacks.
    let thread = std::thread::Builder::new().name(name).stack_size(stack as usize).spawn(move || {
        let _signal_stack = platform::signals::SignalStack::new().expect("guest signal stack");
        thread::enter(guest);
        log::set_thread_name("guest-main");
        for m in &libs {
            if let Some(init) = m.init {
                info!("entering module {} at {}", m.name, loader::describe_addr(init));
                let result = thread::run_entry(guest, init, 0, 0);
                info!("{} init returned {result:#x}", m.name);
            }
        }
        let params = mem::MEM.lock().alloc_internal(mem::PAGE, mem::PROT_CPU_READ | mem::PROT_CPU_WRITE, "entry parameters").expect("entry parameters");
        unsafe {
            *(params as *mut u32) = 1;
            *((params + 8) as *mut u64) = params + 64;
            std::ptr::copy_nonoverlapping(c"eboot.bin".as_ptr(), (params + 64) as *mut _, 10);
        }
        info!("entering eboot at {}", loader::describe_addr(eboot.entry));
        let result = thread::run_entry(guest, eboot.entry, params, hle::kernel::misc::rtld_exit_fn());
        info!("eboot returned {result:#x}");
    }).map_err(|e| e.to_string())?;
    let started = std::time::Instant::now();
    let mut reported = 0;
    let heartbeat_period = if platform::write_watch::play_telemetry() { 1 } else { 5 };
    let close_via_window = relay && std::env::var("DS_RELAY_CLOSE_WINDOW").ok().as_deref() == Some("1");
    let mut close_requested = false;
    let relay_stop = std::env::var_os("DS_RELAY_STOP_FILE").map(PathBuf::from);
    // A file `cpu-profile-now` in the run directory profiles gpu-gfx for the number of seconds
    // it holds (default 10): the self-time profile (`gpu::cpu_profile`) and, with
    // DS_PROFILE_GPU=1, the sampled profile report, written as `trigger-N-*`.
    let mut cpu_window: Option<(std::time::Instant, u64, u32)> = None;
    let mut cpu_draining: Option<(u64, u32)> = None;
    let mut cpu_windows = 0u32;
    let live_stats = std::env::var("DS_LIVE_STATS").ok().as_deref() == Some("1");
    let mut last_live = std::time::Instant::now();
    while !thread.is_finished() {
        if let Some(dir) = crate::run_dir() {
            let trigger = dir.join("cpu-profile-now");
            if cpu_window.is_none() && cpu_draining.is_none() && trigger.exists() {
                let secs = std::fs::read_to_string(&trigger).ok().and_then(|s| s.trim().parse::<u64>().ok()).unwrap_or(10).clamp(1, 120);
                let _ = std::fs::remove_file(&trigger);
                gpu::reset_profile();
                match gpu::cpu_profile::start() {
                    Ok(()) => {
                        cpu_windows += 1;
                        info!("cpu profile window {cpu_windows}: {secs}s from flip {}", gpu::FRAMES.load(std::sync::atomic::Ordering::Relaxed));
                        cpu_window = Some((std::time::Instant::now() + std::time::Duration::from_secs(secs), gpu::FRAMES.load(std::sync::atomic::Ordering::Relaxed), cpu_windows));
                    }
                    Err(e) => warn!("cpu profile window: {e}"),
                }
            }
            if let Some((end, first, n)) = cpu_window {
                if std::time::Instant::now() >= end {
                    gpu::cpu_profile::stop();
                    let flips = gpu::FRAMES.load(std::sync::atomic::Ordering::Relaxed).saturating_sub(first);
                    let _ = std::fs::write(dir.join(format!("trigger-{n}-profile-report.txt")), gpu::profile_report());
                    cpu_window = None;
                    cpu_draining = Some((flips, n));
                }
            }
            if let Some((flips, n)) = cpu_draining {
                if !gpu::cpu_profile::pending() {
                    let _ = std::fs::write(dir.join(format!("trigger-{n}-waits.txt")), gpu::cpu_profile::take_waits(flips));
                    match gpu::cpu_profile::write(&format!("trigger-{n}"), flips) {
                        Ok(()) => info!("cpu profile window {n}: {flips} flips written"),
                        Err(e) => warn!("cpu profile window {n}: {e}"),
                    }
                    cpu_draining = None;
                }
            }
        }
        // Testing only (`DS_LIVE_STATS=1`, the test dashboard): `live.txt` in the run folder,
        // rewritten every 0.25 s with "<ms since start> <flips> <draws>" (0.5 s before 2026-12-04).
        if live_stats && last_live.elapsed() >= std::time::Duration::from_millis(250) {
            last_live = std::time::Instant::now();
            if let Some(dir) = crate::run_dir() {
                use std::sync::atomic::Ordering::Relaxed;
                let line = format!("{} {} {}\n", started.elapsed().as_millis(), gpu::FRAMES.load(Relaxed), gpu::cp::DRAWS.load(Relaxed));
                let tmp = dir.join("live.txt.tmp");
                if std::fs::write(&tmp, line).is_ok() {
                    let _ = std::fs::rename(&tmp, dir.join("live.txt"));
                }
            }
        }
        let seconds = started.elapsed().as_secs();
        if seconds / heartbeat_period > reported {
            reported = seconds / heartbeat_period;
            use std::sync::atomic::Ordering::Relaxed;
            let [upload_bytes, writeback_bytes, upload_runs] = gpu::fe2::traffic_counters();
            let [uffd_takes, uffd_scans, uffd_pages, uffd_ns, _, uffd_errors, _] = platform::write_watch::counters();
            let [dirty_pages, unarmable_pages] = gpu::resident::dirty_counters();
            let [kernel_read_shorts, kernel_read_eof, kernel_read_errors] = mem::KERNEL_READ_STATUS.each_ref().map(|v| v.load(Relaxed));
            info!("Linux heartbeat: {seconds}s flips={} submits={} draws={} dispatches={} recovered_faults={} direct_faults={} kernel_io_retries={} kernel_read_shorts={kernel_read_shorts} kernel_read_eof={kernel_read_eof} kernel_read_errors={kernel_read_errors} upload_bytes={upload_bytes} writeback_bytes={writeback_bytes} upload_runs={upload_runs} dirty_pages={dirty_pages} unarmable_pages={unarmable_pages} uffd_takes={uffd_takes} uffd_scans={uffd_scans} uffd_pages={uffd_pages} uffd_ns={uffd_ns} uffd_errors={uffd_errors} mapping_waits={} mapping_wait_us={} reader_waits={} reader_wait_us={} write_fault_gate={}/{}/{} table_waits={}/{}us/{}/{}us",
                gpu::FRAMES.load(Relaxed), gpu::SUBMITS.load(Relaxed), gpu::cp::DRAWS.load(Relaxed), gpu::cp::DISPATCHES.load(Relaxed),
                platform::signals::RECOVERED.load(Relaxed), platform::signals::DIRECT.load(Relaxed), mem::KERNEL_IO[1].load(Relaxed), gpu::resident::ARM_WAITS_ALL[0].load(std::sync::atomic::Ordering::Relaxed), gpu::resident::ARM_WAITS_ALL[1].load(std::sync::atomic::Ordering::Relaxed), mem::GUEST_READER_WAITS[0].load(Relaxed), mem::GUEST_READER_WAITS[1].load(Relaxed),
                gpu::resident::WRITE_FAULT_GATE[0].load(Relaxed), gpu::resident::WRITE_FAULT_GATE[1].load(Relaxed), gpu::resident::WRITE_FAULT_GATE[2].load(Relaxed),
                mem::MEM_WAITS[0].load(Relaxed), mem::MEM_WAITS[1].load(Relaxed) / 1000, mem::MEM_WAITS[2].load(Relaxed), mem::MEM_WAITS[3].load(Relaxed) / 1000);
            // The player's position (the gameplay camera's copy, while it takes stick input
            // freely), to place each stretch of the play on the map.
            {
                // Mapping changes (the stutter's writers on the kernel's mmap_lock), cumulative:
                // load-independent counts for A/Bs on a busy machine.
                let h: Vec<u64> = mem::HOST_CALLS.iter().map(|c| c.load(Relaxed)).collect();
                let [sp_over, sp_unmap, sp_prot] = crate::sections::split_counts();
                info!("Linux mapping: {seconds}s map_gen={} commits={} commit_us={} decommits={} decommit_us={} protects={} protect_us={} unmaps={} unmap_us={} splits_over={sp_over} splits_unmapped={sp_unmap} splits_protected={sp_prot}",
                    mem::MAP_GEN.load(Relaxed), h[0], h[1] / 1000, h[2], h[3] / 1000, h[5], h[6] / 1000, h[7], h[8] / 1000);
            }
            info!("Linux MEM: {seconds}s {}", mem::holds_line());
            if let Some(v) = vmstat_line() { info!("Linux vmstat: {seconds}s {v} thp_disabled={}", THP_DISABLED.load(Relaxed)); }
            if let Some(n) = HUGE_NOTE.get() {
                static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
                if !LOGGED.swap(true, Relaxed) {
                    info!("Linux huge pages and counters: {n}");
                }
            }
            if let Some([x, y, z]) = crate::camhook::player_pos() { info!("Linux position: {seconds}s at {x:.1} {y:.1} {z:.1}"); }
            if platform::write_watch::play_telemetry() {
                let [fg_packets, fg_real_shown, fg_generated_shown, fg_repeats, fg_drops, fg_copy_ns, fg_age_ns] = gpu::framegen::adaptive_counters();
                info!("Linux adaptive: {seconds}s fg_packets={fg_packets} fg_real_shown={fg_real_shown} fg_generated_shown={fg_generated_shown} fg_repeats={fg_repeats} fg_drops={fg_drops} fg_copy_ns={fg_copy_ns} fg_age_ns={fg_age_ns}");
                info!("Linux play: {seconds}s {}", play_counters().iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(" "));
            }
            // (`DS_LINUX_INTERVAL_SHOTS=1`, testing only: a screenshot every `DS_LINUX_SHOT_SECONDS`,
            // 5 by default: short-lived artifacts show in more of them. ~18 MB each at 4K; the run
            // directory's screenshots are diagnosis, cleaned up. Off in play: each took a core for
            // ~0.5 s.)
            // (The vertex outlier census drains at presents; offscreen runs have none.)
            if offscreen && gpu::shaders::vs_outlier().is_some() {
                gpu::exec::outlier_note(crate::log::elapsed_ms(), gpu::FRAMES.load(std::sync::atomic::Ordering::Relaxed));
            }
            static SHOT_SECONDS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
            let every = *SHOT_SECONDS.get_or_init(|| std::env::var("DS_LINUX_SHOT_SECONDS").ok().and_then(|v| v.parse().ok()).filter(|&n| n > 0).unwrap_or(5));
            // (Not inside a relay measurement window: a 4K screenshot's readback and PNG encoding took a core
            // for ~0.5 s every 5 s, the CPU's clocks dropped ~0.4 GHz and the save point measured 59.4
            // fps instead of 59.9, 2026-12-02.)
            if !headless && seconds % every == 0 && !prepplay::MEASURING.load(std::sync::atomic::Ordering::Relaxed) && std::env::var("DS_LINUX_INTERVAL_SHOTS").ok().as_deref() == Some("1") {
                let mut shot = hle::libs::videoout::SHOT_REQUEST.lock();
                if shot.is_none() { *shot = Some(format!("elapsed-{seconds:04}s")); }
            }
        }
        if relay {
            let result = prepplay::RELAY_RESULT.load(std::sync::atomic::Ordering::Acquire);
            if result >= 0 {
                if result == 0 && close_via_window {
                    if !close_requested {
                        info!("relay requesting SDL window-close event after successful gameplay");
                        gpu::vk::window::request_close()?;
                        close_requested = true;
                    }
                } else { shutdown(result); }
            }
        }
        if relay_stop.as_ref().is_some_and(|p| p.is_file()) {
            info!("relay thermal/cancellation stop requested; flushing completed saves");
            shutdown(75);
        }
        if let Some((path, offset)) = control_file.as_mut() { control::poll_file(path, offset); }
        control::rpc::poll();
        if run_seconds.is_some_and(|limit| seconds >= limit) {
            info!("bounded Linux run finished after {seconds}s; waiting for frame PNG writers");
            hle::libs::videoout::wait_shots();
            shutdown(0);
        }
        if !headless && !gpu::vk::window::poll() { info!("SDL window-close received; flushing completed saves"); quit::wait_for_saves(); shutdown(0); }
        // The title menu's Exit Game and the PC page's Save and Quit to Desktop (`quit`): until
        // 2026-11-27 only the Windows loop read the request, and on Linux both did nothing.
        if quit::REQUESTED.load(std::sync::atomic::Ordering::SeqCst) {
            info!("quit: the session ends (the player's Exit Game)");
            quit::wait_for_saves();
            shutdown(0);
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    thread.join().map_err(|_| "guest thread panicked")?;
    shutdown(0)
}


/// The "Linux play:" heartbeat's counters, cumulative (the RPC server's `status` too).
pub fn play_counters() -> Vec<(&'static str, u64)> {
    let [fg_generated, fg_dispatches, fg_ns, fg_pace_ns, fg_retired, fg_pool_deferred, fg_failed] = gpu::framegen::telemetry();
    let [pb_hits, pb_refused, pb_missing, pb_source_calls, pb_source_ns, pb_active] = gpu::pcache::play_counters();
    let [ww_samples, ww_mapping_ns, ww_lock_ns, ww_work_ns, ww_regions, ww_journal, ww_writers] = platform::write_watch::detail();
    let [texture_zero_parts, texture_missing_parts, texture_gpu_upload_bytes, texture_upload_ns, texture_remaps] = gpu::images::play_counters();
    let rs = gpu::resident::REMAP_STATS.each_ref().map(|v| v.load(std::sync::atomic::Ordering::Relaxed));
    let rp = gpu::resident::REMAP_PARTS.each_ref().map(|v| v.load(std::sync::atomic::Ordering::Relaxed));
    let aw = gpu::resident::ARM_WAITS.each_ref().map(|v| v.load(std::sync::atomic::Ordering::Relaxed));
    let vr = platform::vma_rejoin::counters();
    vec![("fg_generated", fg_generated), ("fg_dispatches", fg_dispatches), ("fg_ns", fg_ns), ("fg_pace_ns", fg_pace_ns), ("fg_retired", fg_retired),
        ("fg_pool_deferred", fg_pool_deferred), ("fg_failed", fg_failed), ("pb_hits", pb_hits), ("pb_refused", pb_refused), ("pb_missing", pb_missing),
        ("pb_source_calls", pb_source_calls), ("pb_source_ns", pb_source_ns), ("pb_active", pb_active), ("ww_samples", ww_samples),
        ("ww_mapping_ns", ww_mapping_ns), ("ww_lock_ns", ww_lock_ns), ("ww_work_ns", ww_work_ns), ("ww_regions", ww_regions), ("ww_journal", ww_journal),
        ("ww_writers", ww_writers), ("texture_zero_parts", texture_zero_parts), ("texture_missing_parts", texture_missing_parts),
        ("texture_gpu_upload_bytes", texture_gpu_upload_bytes), ("texture_upload_ns", texture_upload_ns), ("texture_remaps", texture_remaps),
        ("remaps", rs[0]), ("remap_held_us", rs[1]), ("remap_wait_us", rs[2]), ("remap_max_us", rs[3]), ("remap_kernel_us", rp[0]), ("remap_settled_us", rp[1]),
        ("arm_waits", aw[0]), ("arm_wait_us", aw[1]), ("arm_wait_max_us", aw[2]),
        ("arm_waits_all", gpu::resident::ARM_WAITS_ALL[0].load(std::sync::atomic::Ordering::Relaxed)),
        ("arm_wait_all_us", gpu::resident::ARM_WAITS_ALL[1].load(std::sync::atomic::Ordering::Relaxed)),
        ("rejoin_blocks_looked", vr[0]), ("rejoin_blocks", vr[1]), ("rejoin_runs", vr[2]), ("rejoin_pieces_removed", vr[3]),
        ("rejoin_guard_us", vr[4]), ("rejoin_failed", vr[5]), ("rejoin_marks_lost", vr[6])]
}

/// A few of the "Linux heartbeat:" counters (the RPC server's `status`).
pub fn heartbeat_counters() -> Vec<(&'static str, u64)> {
    use std::sync::atomic::Ordering::Relaxed;
    vec![("flips", gpu::FRAMES.load(Relaxed)), ("submits", gpu::SUBMITS.load(Relaxed)), ("draws", gpu::cp::DRAWS.load(Relaxed)),
        ("dispatches", gpu::cp::DISPATCHES.load(Relaxed)), ("recovered_faults", platform::signals::RECOVERED.load(Relaxed)),
        ("direct_faults", platform::signals::DIRECT.load(Relaxed))]
}

pub const EXIT_DEVICE_LOST:u32=5;
pub const EXIT_NO_GPU:u32=11;
pub const EXIT_MEMORY:u32=7;
pub fn keep_run(reason:&str){warn!("retaining Linux run diagnostics: {reason}");}
pub fn no_gpu_exit(reason:&str)->!{fatal_exit(EXIT_NO_GPU,reason)}
/// SDL Ctrl+F10: keep the window responsive while gathering thread evidence.
pub(crate) fn stacks_hotkey() {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    static BUSY: AtomicBool = AtomicBool::new(false);
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    if BUSY.swap(true, Ordering::SeqCst) { return; }
    let spawned = std::thread::Builder::new().name("stacks-hotkey".into()).spawn(|| {
        let result = (|| -> std::io::Result<()> {
            let root = run_dir().ok_or_else(|| std::io::Error::other("no run directory"))?;
            let dir = root.join(format!("threads-{}", SERIAL.fetch_add(1, Ordering::Relaxed)));
            std::fs::create_dir_all(&dir)?;
            platform::hang::dump(&dir, "Ctrl+F10 thread report")?;
            info!("Ctrl+F10: thread waits, stack samples and mappings in {}", dir.display());
            Ok(())
        })();
        if let Err(e) = result { warn!("Ctrl+F10 thread report: {e}"); }
        BUSY.store(false, Ordering::SeqCst);
    });
    if spawned.is_err() { BUSY.store(false, Ordering::SeqCst); }
}

/// Freezes caught as they happen: no flip for FREEZE_SECS once flips have begun (a 92 s one in
/// play on 2026-12-01, the graphics CP inside one page check, with nothing to say where) writes
/// the Ctrl+F10 thread report, at most FREEZE_REPORTS a session, one a freeze
/// (`DS_FREEZE_REPORT=0`: never).
fn start_freeze_watch() {
    const FREEZE_SECS: u64 = 8;
    const FREEZE_REPORTS: u32 = 3;
    if std::env::var("DS_FREEZE_REPORT").ok().as_deref() == Some("0") { return; }
    let _ = std::thread::Builder::new().name("freeze-watch".into()).spawn(|| {
        use std::sync::atomic::Ordering;
        let (mut last, mut since, mut reported, mut made) = (0u64, std::time::Instant::now(), false, 0u32);
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
            let f = gpu::FRAMES.load(Ordering::Relaxed);
            if f != last { (last, since, reported) = (f, std::time::Instant::now(), false); continue; }
            if f < 100 || reported || made >= FREEZE_REPORTS || since.elapsed().as_secs() < FREEZE_SECS { continue; }
            reported = true;
            made += 1;
            let Some(root) = run_dir() else { continue };
            let dir = root.join(format!("freeze-{f}"));
            if std::fs::create_dir_all(&dir).is_err() { continue; }
            warn!("no flip for {} s after flip {f}: thread report in {}", since.elapsed().as_secs(), dir.display());
            if let Err(e) = platform::hang::dump(&dir, "freeze: no flip") { warn!("freeze report: {e}"); }
            if gpu::vk::try_ctx().is_some() { info!("gpu queues at the freeze:\n{}", gpu::status()); }
        }
    });
}

pub fn hung(why:&str,code:i32)->!{
    if let Some(dir) = run_dir() {
        if let Err(e) = platform::hang::dump(dir, why) { eprintln!("hang evidence: {e}"); }
    }
    gpu::pcache::clear_crash_suspects_keep_inflight();
    fatal_exit(code as u32,why)
}

/// Whether a DRM device of NVIDIA's (PCI vendor 0x10de) is present: the renderer prefers
/// NVIDIA when several GPUs exist, and section-backed memory is importable there alone.
fn nvidia_present() -> bool {
    let Ok(cards) = std::fs::read_dir("/sys/class/drm") else { return false };
    cards.flatten().any(|c| {
        std::fs::read_to_string(c.path().join("device/vendor")).is_ok_and(|v| v.trim().eq_ignore_ascii_case("0x10de"))
    })
}

#[cfg(test)]
mod linux_shutdown_tests {
    #[test]
    fn process_lifetime_workers_skip_dso_teardown() {
        if std::env::var_os("REGALIANT_SHUTDOWN_TEST").is_some() {
            extern "C" fn unsafe_teardown() { unsafe { libc::_exit(99) } }
            assert_eq!(unsafe { libc::atexit(unsafe_teardown) }, 0);
            std::thread::spawn(|| loop { std::thread::park(); });
            super::shutdown(0);
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "linux_shutdown_tests::process_lifetime_workers_skip_dso_teardown", "--nocapture"])
            .env("REGALIANT_SHUTDOWN_TEST", "1").output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    }
}

/// A profile-instrumented build writes its counters here (upstream's `pgo_write`; Linux builds
/// are not profile-instrumented).
fn pgo_write() {}
