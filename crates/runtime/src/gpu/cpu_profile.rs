//! Bounded, opt-in gpu-gfx attribution. TLS accumulators never drop events at a trace
//! capacity. TSC measures elapsed self time (including preemption), not scheduled CPU.
//! Started by Linux's `cpu-profile-now` trigger file (`linux_main`) or the relay
//! (`window`). The threads whose names start with
//! `gpu-gfx-par` (the graphics CP's parallel recording workers)
//! are tallied too, summed over
//! them, written beside it as `<label>-par-cpu-self.json`.
#[derive(Clone, Copy)]
#[repr(usize)]
pub enum Part {
    PacketLoop, PacketDispatch, Registers, StateChange, Draw, Dispatch, ShaderPrepare,
    BindStage, Descriptors, Barrier, ImageLookup, BufferLookup, Fe2Placement,
    ResourceSync, Parallel, Wait, Fe2Ensure, Fe2Versions, Fe2Memo, Fe2Take, Fe2Upload, OtherTake,
}
mod imp {
    use super::Part;
    use std::{cell::RefCell, marker::PhantomData, rc::Rc, sync::atomic::{AtomicU8, AtomicU64, Ordering::*}};
    const N: usize = 22;
    const NAMES: [&str; N] = ["packet loop", "packet dispatch", "register writes", "state-change detection",
        "draw emission", "dispatch emission", "shader preparation", "resource binding", "descriptor building",
        "barrier computation", "image lookup", "buffer lookup", "FE2 placement", "resource synchronization",
        "parallel planning", "waits", "FE2 ensure/upload checks", "FE2 fine-page version checks", "FE2 placement memo",
        "FE2 write-watch takes", "FE2 uploads", "other write-watch takes"];
    // 0 idle, 1 accumulating, 2 drain. Only gpu-gfx owns its TLS. Publication happens
    // on its next scope boundary, clipping open scopes; the control thread never reads live TLS.
    static STATE: AtomicU8 = AtomicU8::new(0);
    static GENERATION: AtomicU64 = AtomicU64::new(0);
    static STOP: AtomicU64 = AtomicU64::new(0);
    static RESULT: parking_lot::Mutex<Option<Tally>> = parking_lot::Mutex::new(None);
    /// Global work counters at the window's start and stop (`counters`; their differences go in
    /// gpu-gfx's file as "counters").
    static SNAP: parking_lot::Mutex<[Option<Vec<(&'static str, u64)>>; 2]> = parking_lot::Mutex::new([None, None]);
    /// Counters of work the window's frames did beside the scopes: stage preparations by path,
    /// plans analyzed, translations, stored pipelines made inline by draws, mapping changes and
    /// readable-range cache misses.
    fn counters() -> Vec<(&'static str, u64)> {
        let mut v = crate::gpu::shaders::window_counters();
        let l = |c: &std::sync::atomic::AtomicU64| c.load(Relaxed);
        v.push(("pipelines made inline by draws", l(&crate::gpu::exec::draw::INLINE_STATS[0])));
        v.push(("inline pipeline ns", l(&crate::gpu::exec::draw::INLINE_STATS[1])));
        v.extend(crate::mem::window_counters());
        v.push(("process page faults", page_faults()));
        v
    }
    #[derive(Clone, Copy, Default)]
    struct Count { calls: u64, inclusive: u64, own: u64 }
    #[derive(Clone, Copy, Default)]
    struct Entry { part: usize, begin: u64, children: u64, in_run: bool }
    struct Tally {
        generation: u64, counts: [Count; N], stack: [Entry; 128], depth: usize,
        overflow: u64, first: u64, last: u64, cpu_start: u64, cpu_end: u64, nesting_errors: u64,
        /// The thread's kernel time (`kernel_ns`) at its first scope and at its publication.
        kernel_start: u64, kernel_end: u64,
        /// The part of `counts` entered inside a parallel run's part (`set_in_run`).
        run_counts: [Count; N],
    }
    impl Default for Tally {
        fn default() -> Self { Self { generation:0, counts:[Count::default();N], stack:[Entry::default();128], depth:0, overflow:0, first:0, last:0, cpu_start:0, cpu_end:0, nesting_errors:0, kernel_start:0, kernel_end:0, run_counts:[Count::default();N] } }
    }
    thread_local! {
        /// This thread records a parallel run's part (`set_in_run`).
        static IN_RUN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    /// The command processor's recording is inside a parallel run's part (its own chunk, a
    /// held run's or a stretch past a run: `Cp::fe2_set_run`) or not: the profile's scopes
    /// entered meanwhile are also tallied apart (`run_*` in the files).
    #[inline]
    pub fn set_in_run(on: bool) { IN_RUN.with(|c| c.set(on)); }
    impl Tally {
        fn enter(&mut self, part: Part, t: u64) -> bool {
            if self.depth == self.stack.len() { self.overflow += 1; return false; }
            if self.first == 0 { self.first = t; }
            self.stack[self.depth] = Entry { part:part as usize, begin:t, children:0, in_run:IN_RUN.with(|c| c.get()) };
            self.depth += 1;
            true
        }
        fn leave(&mut self, t: u64) {
            self.depth -= 1;
            let e = self.stack[self.depth];
            let elapsed = t.saturating_sub(e.begin);
            if e.in_run {
                let c = &mut self.run_counts[e.part];
                c.calls += 1; c.inclusive += elapsed; c.own += elapsed.saturating_sub(e.children);
            }
            let c = &mut self.counts[e.part];
            c.calls += 1; c.inclusive += elapsed; c.own += elapsed.saturating_sub(e.children);
            if self.depth > 0 { self.stack[self.depth - 1].children += elapsed; }
            self.last = t;
        }
    }
    thread_local! {
        static GFX: bool = crate::log::thread_name() == "gpu-gfx";
        static PAR: bool = { let n = crate::log::thread_name(); n != "gpu-gfx" && n.starts_with(par_prefix()) };
        static LOCAL: RefCell<Tally> = RefCell::new(Tally::default());
    }
    /// The thread-name prefix of the threads tallied together beside gpu-gfx.
    fn par_prefix() -> &'static str {
        "gpu-gfx-par"
    }
    /// gpu-gfx published its tally (the profile drained; the `PAR` threads publish as they come by).
    static GFX_DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    /// The `PAR` threads' tallies summed: (tally, threads).
    static PAR_RESULT: parking_lot::Mutex<Option<(Tally, u64)>> = parking_lot::Mutex::new(None);
    fn tallied() -> bool { GFX.with(|g| *g) || PAR.with(|p| *p) }
    #[inline]
    fn ticks() -> u64 { unsafe { core::arch::x86_64::_mm_lfence(); let t=core::arch::x86_64::_rdtsc(); core::arch::x86_64::_mm_lfence(); t } }
    #[cfg(target_os = "linux")]
    fn cpu_ns() -> u64 {
        let mut t: libc::timespec = unsafe { std::mem::zeroed() };
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut t); }
        t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
    }
    /// (Windows: the thread's cycle count, QueryThreadCycleTime, at the time-stamp counter's rate.)
    #[cfg(not(target_os = "linux"))]
    fn cpu_ns() -> u64 {
        (crate::gpu::threadcpu::own_cycles() as f64 * 1e9 / crate::hle::kernel::time::tsc_hz().max(1) as f64) as u64
    }
    /// The thread's kernel-mode time (GetThreadTimes: sampled at the clock tick, so summed over
    /// threads and frames; page faults, mapping calls); 0 elsewhere.
    #[cfg(windows)]
    fn kernel_ns() -> u64 {
        use crate::platform::os::Win32::{Foundation::FILETIME, System::Threading::{GetCurrentThread, GetThreadTimes}};
        let z = || FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut c, mut e, mut k, mut u) = (z(), z(), z(), z());
        if unsafe { GetThreadTimes(GetCurrentThread(), &mut c, &mut e, &mut k, &mut u) } == 0 { return 0; }
        ((k.dwHighDateTime as u64) << 32 | k.dwLowDateTime as u64) * 100
    }
    #[cfg(not(windows))]
    fn kernel_ns() -> u64 { 0 }
    /// The process's page faults so far (Windows; 0 elsewhere).
    #[cfg(windows)]
    fn page_faults() -> u64 {
        use crate::platform::os::Win32::System::{ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS}, Threading::GetCurrentProcess};
        let mut c: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
        c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) } == 0 { 0 } else { c.PageFaultCount as u64 }
    }
    #[cfg(not(windows))]
    fn page_faults() -> u64 { 0 }
    pub struct Scope { entered: Option<usize>, generation: u64, _local: PhantomData<Rc<()>> }
    /// (Inlined whole, its work while profiling out of line: the graphics CP opens one per packet
    /// and register write, and the out-of-line call was ~0.9% of its samples with profiling off,
    /// P69 2026-12-02.)
    #[inline(always)]
    pub fn scope(part: Part) -> Scope {
        let state = STATE.load(Acquire);
        if state == 0 {
            return Scope { entered: None, generation: 0, _local: PhantomData };
        }
        scope_slow(part, state)
    }
    #[cold]
    #[inline(never)]
    fn scope_slow(part: Part, state: u8) -> Scope {
        let mut generation = 0;
        let entered = if state == 1 && tallied() { LOCAL.with(|local| {
            let mut t = local.borrow_mut();
            generation = GENERATION.load(Relaxed);
            if t.generation != generation { *t = Tally { generation, cpu_start:cpu_ns(), kernel_start:kernel_ns(), ..Tally::default() }; }
            t.enter(part, ticks()).then_some(t.depth - 1)
        }) } else { None };
        if state == 2 { publish(); }
        Scope { entered, generation, _local:PhantomData }
    }
    impl Drop for Scope {
        #[inline(always)]
        fn drop(&mut self) {
            if let Some(depth) = self.entered {
                scope_leave(depth, self.generation);
            }
        }
    }
    #[cold]
    #[inline(never)]
    fn scope_leave(depth: usize, generation: u64) {
        let end = ticks();
        let stop = STOP.load(Acquire);
        LOCAL.with(|local| {
            let mut t = local.borrow_mut();
            if t.generation != generation { return; } // guard from an already published window
            if t.depth != depth + 1 { t.nesting_errors += 1; }
            t.leave(if stop == 0 { end } else { end.min(stop) });
        });
        if STATE.load(Relaxed) == 2 { publish(); }
    }
    fn publish() {
        let gfx = GFX.with(|g| *g);
        if !gfx && !PAR.with(|p| *p) { return; }
        LOCAL.with(|local| {
            let mut t = local.borrow_mut();
            if STATE.load(Acquire) != 2 { return; }
            // (Once per thread and window: a published tally's generation is 0.)
            if t.generation != GENERATION.load(Relaxed) || (gfx && GFX_DONE.load(Acquire)) { return; }
            if t.cpu_end == 0 { t.cpu_end = cpu_ns(); t.kernel_end = kernel_ns(); }
            // A command buffer may span many frames. Do not wait for its outer
            // guard to leave: close every active scope at STOP on this owning
            // thread, then make later drops inert through the generation check.
            let stop = STOP.load(Acquire);
            while t.depth > 0 { t.leave(stop); }
            let mine = std::mem::take(&mut *t);
            if gfx {
                *RESULT.lock() = Some(mine);
                GFX_DONE.store(true, Release);
            } else {
                let mut g = PAR_RESULT.lock();
                let (sum, threads) = g.get_or_insert_with(|| (Tally::default(), 0));
                for (a, b) in sum.counts.iter_mut().zip(mine.counts.iter()).chain(sum.run_counts.iter_mut().zip(mine.run_counts.iter())) { a.calls += b.calls; a.inclusive += b.inclusive; a.own += b.own; }
                sum.overflow += mine.overflow; sum.nesting_errors += mine.nesting_errors;
                sum.first = if sum.first == 0 { mine.first } else { sum.first.min(mine.first) };
                sum.last = sum.last.max(mine.last);
                // (Thread CPU summed over the threads: cpu_start 0, cpu_end the sum.)
                sum.cpu_end += mine.cpu_end.saturating_sub(mine.cpu_start);
                sum.kernel_end += mine.kernel_end.saturating_sub(mine.kernel_start);
                *threads += 1;
            }
        });
    }
    pub fn start() -> Result<(), String> {
        if pending() { return Err("CPU self profile already active".into()); }
        *RESULT.lock() = None;
        *PAR_RESULT.lock() = None;
        GFX_DONE.store(false, Release);
        STOP.store(0, Relaxed);
        *SNAP.lock() = [Some(counters()), None];
        GENERATION.fetch_add(1, Relaxed);
        STATE.store(1, Release);
        Ok(())
    }
    pub fn stop() {
        STOP.store(ticks(), Release);
        SNAP.lock()[1] = Some(counters());
        STATE.store(2, Release);
    }
    /// Running, or stopped with gpu-gfx's tally not yet published.
    pub fn pending() -> bool {
        match STATE.load(Acquire) { 0 => false, 1 => true, _ => !GFX_DONE.load(Acquire) }
    }
    /// Whether gpu-gfx is being profiled now (its waits are tallied by reason, `note_wait`).
    #[inline]
    pub fn active() -> bool { STATE.load(Acquire) == 1 && GFX.with(|gfx| *gfx) }
    static WAITS: parking_lot::Mutex<Option<std::collections::HashMap<String, (u64, u64)>>> = parking_lot::Mutex::new(None);
    /// A gpu-gfx wait of `ns` while profiling, by its reason (`timeline::Wait::end`'s name up
    /// to its first parenthesis).
    pub fn note_wait(name: &str, ns: u64) {
        let mut key = name.split(" (").next().unwrap_or(name).split(" #").next().unwrap_or(name).to_string();
        // Own-batch waits by their flush reason (`Exec::flush`).
        if let Some(r) = name.split("reason ").nth(1) { key = format!("{key}: {}", r.split(", stages").next().unwrap_or(r)); }
        // Slot waits by what the slot's batch was still doing (`Exec` batch slots).
        if let Some(r) = name.split("initial ").nth(1) { key = format!("{key}: {}", r.split(',').next().unwrap_or(r)); }
        let mut m = WAITS.lock();
        let e = m.get_or_insert_with(Default::default).entry(key).or_default();
        e.0 += 1;
        e.1 += ns;
    }
    /// The waits noted since the last call, longest first, per flip.
    pub fn take_waits(flips: u64) -> String {
        let mut v: Vec<_> = WAITS.lock().take().unwrap_or_default().into_iter().collect();
        v.sort_by(|a, b| b.1.1.cmp(&a.1.1));
        v.iter().map(|(k, (n, ns))| format!("{:8.3} ms/flip {:8.1} calls/flip  {k}\n", *ns as f64 / 1e6 / flips.max(1) as f64, *n as f64 / flips.max(1) as f64)).collect()
    }
    pub fn write(label: &str, flips: u64) -> Result<(), String> {
        // (The `PAR` threads that came by since the stop are in; later ones are left out.)
        if STATE.load(Acquire) == 2 && GFX_DONE.load(Acquire) { STATE.store(0, Release); }
        let par = PAR_RESULT.lock().take();
        let t = RESULT.lock().take().ok_or("no gpu-gfx CPU self profile")?;
        if let Some((p, threads)) = par {
            write_one(&format!("{label}-par"), flips, &p, Some(threads), None)?;
        }
        let snap = std::mem::take(&mut *SNAP.lock());
        let counters = match snap {
            [Some(a), Some(b)] => Some(serde_json::Value::Object(a.iter().zip(b.iter()).map(|(x, y)| (x.0.to_string(), serde_json::json!(y.1.saturating_sub(x.1)))).collect())),
            _ => None,
        };
        write_one(label, flips, &t, None, counters)
    }
    fn write_one(label: &str, flips: u64, t: &Tally, threads: Option<u64>, counters: Option<serde_json::Value>) -> Result<(), String> {
        let hz = crate::hle::kernel::time::tsc_hz() as f64;
        let mut rows: Vec<_> = t.counts.iter().enumerate().filter(|(_,c)| c.calls > 0).map(|(i,c)| serde_json::json!({
            "name":NAMES[i], "calls":c.calls, "self_ticks":c.own, "inclusive_ticks":c.inclusive,
            "self_ms_per_flip":c.own as f64 * 1000. / hz / flips.max(1) as f64,
            "inclusive_ms_per_flip":c.inclusive as f64 * 1000. / hz / flips.max(1) as f64,
            "run_calls":t.run_counts[i].calls,
            "run_self_ms_per_flip":t.run_counts[i].own as f64 * 1000. / hz / flips.max(1) as f64,
        })).collect();
        rows.sort_by(|a,b| b["self_ticks"].as_u64().cmp(&a["self_ticks"].as_u64()));
        let top: Vec<_> = rows.iter().filter(|r| r["name"] != "waits").take(10).cloned().collect();
        let data = serde_json::json!({"phase":label,"flips":flips,"tsc_hz":hz,"overflow":t.overflow,"threads":threads.map_or(serde_json::json!(["gpu-gfx"]), |n| serde_json::json!({"prefix":par_prefix(),"count":n})),
            "valid":t.overflow == 0 && t.nesting_errors == 0 && t.first != 0 && flips >= 16,
            "nesting_errors":t.nesting_errors, "thread_cpu_ms_per_flip":t.cpu_end.saturating_sub(t.cpu_start) as f64 / 1e6 / flips.max(1) as f64,"rows":rows,"top10":top,
            "elapsed_ms":t.last.saturating_sub(t.first) as f64 * 1000. / hz,
            "note":"Nested self elapsed TSC time, excludes instrumented children/waits; includes preemption and instrumentation overhead. Not scheduled CPU. Separate from clean FPS. No event-cap loss."});
        let mut data = data;
        if let Some(c) = counters {
            data["counters"] = c;
        }
        data["thread_kernel_ms_per_flip"] = serde_json::json!(t.kernel_end.saturating_sub(t.kernel_start) as f64 / 1e6 / flips.max(1) as f64);
        let dir = crate::run_dir().ok_or("no run directory")?;
        std::fs::write(dir.join(format!("{label}-cpu-self.json")),data.to_string()).map_err(|e| e.to_string())
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        #[ignore = "CPU timing diagnostic; run release with --nocapture"]
        fn disabled_scope_cost() {
            assert_eq!(STATE.load(Acquire),0);
            let start=std::time::Instant::now();
            for _ in 0..1_000_000 { drop(std::hint::black_box(scope(Part::PacketLoop))); }
            eprintln!("disabled CPU scope: {:.2} ns/call",start.elapsed().as_nanos() as f64 / 1_000_000.);
        }
        /// (The tests that start profiles share the process's profile state.)
        static SERIAL: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
        #[test]
        fn par_threads_merge_beside_gfx() {
            let _serial = SERIAL.lock();
            crate::hle::kernel::time::init(); // (cpu_ns on Windows)
            start().unwrap();
            let b = std::sync::Arc::new(std::sync::Barrier::new(5));
            let hs: Vec<_> = ["gpu-gfx-par0", "gpu-gfx-par1", "gpu-gfx", "gpu-acb0x50"].iter().map(|n| {
                let b = b.clone();
                std::thread::Builder::new().name(n.to_string()).spawn(move || {
                    let s = scope(Part::Draw);
                    b.wait(); b.wait();
                    drop(s);
                }).unwrap()
            }).collect();
            b.wait();
            stop();
            b.wait();
            for h in hs { h.join().unwrap(); }
            assert!(!pending());
            let (p, threads) = PAR_RESULT.lock().take().unwrap();
            assert_eq!(threads, 2);
            assert_eq!(p.counts[Part::Draw as usize].calls, 2);
            assert_eq!(p.nesting_errors, 0);
            assert!(p.first != 0 && p.last == STOP.load(Acquire));
            let t = RESULT.lock().take().unwrap();
            assert_eq!(t.counts[Part::Draw as usize].calls, 1);
            // A worker coming by after the drain adds nothing.
            std::thread::Builder::new().name("gpu-gfx-par2".into()).spawn(|| drop(scope(Part::Draw))).unwrap().join().unwrap();
            assert!(PAR_RESULT.lock().is_none());
        }
        #[test]
        fn tls_profile_clips_open_scopes_without_waiting_for_the_command_buffer() {
            let _serial = SERIAL.lock();
            crate::hle::kernel::time::init(); // (cpu_ns on Windows)
            std::thread::Builder::new().name("gpu-gfx".into()).spawn(|| {
                start().unwrap();
                let outer=scope(Part::PacketLoop);
                let inner=scope(Part::Wait);
                stop();
                drop(inner); assert!(!pending());
                let t=RESULT.lock().take().unwrap();
                assert_eq!(t.counts[Part::PacketLoop as usize].calls,1);
                assert_eq!(t.counts[Part::Wait as usize].calls,1);
                assert_eq!(t.last,STOP.load(Acquire));
                assert_eq!(t.nesting_errors,0);
                start().unwrap();
                let next=scope(Part::Registers);
                drop(outer); // the old command buffer may finish in a new profile
                stop(); drop(next);
                let t=RESULT.lock().take().unwrap();
                assert_eq!(t.counts[Part::Registers as usize].calls,1);
                assert_eq!(t.counts[Part::PacketLoop as usize].calls,0);
                assert_eq!(t.nesting_errors,0);
            }).unwrap().join().unwrap();
        }
        #[test]
        fn in_run_scopes_are_tallied_apart() {
            let mut t = Tally::default();
            assert!(t.enter(Part::Draw,10)); t.leave(20);
            set_in_run(true);
            assert!(t.enter(Part::Draw,30));
            set_in_run(false);
            t.leave(45);
            assert_eq!(t.counts[Part::Draw as usize].calls,2);
            assert_eq!(t.counts[Part::Draw as usize].own,25);
            assert_eq!(t.run_counts[Part::Draw as usize].calls,1);
            assert_eq!(t.run_counts[Part::Draw as usize].own,15);
        }
        #[test]
        fn nested_self_time_excludes_children_and_waits() {
            let mut t = Tally::default();
            assert!(t.enter(Part::PacketLoop,10));
            assert!(t.enter(Part::BindStage,20));
            assert!(t.enter(Part::Wait,25)); t.leave(45); t.leave(70); t.leave(110);
            assert_eq!(t.counts[Part::PacketLoop as usize].own,50);
            assert_eq!(t.counts[Part::BindStage as usize].own,30);
            assert_eq!(t.counts[Part::Wait as usize].own,20);
            assert_eq!(t.counts.iter().map(|c| c.own).sum::<u64>(),100);
        }
        #[test]
        fn all_calls_survive_the_old_event_limit() {
            let mut t = Tally::default();
            for i in 0..300_000 { assert!(t.enter(Part::Registers,i*2)); t.leave(i*2+1); }
            assert_eq!(t.counts[Part::Registers as usize].calls,300_000);
            assert_eq!(t.counts[Part::Registers as usize].own,300_000);
            assert_eq!(t.overflow,0);
        }
        #[test]
        fn stop_clips_open_scopes_and_overflow_is_visible() {
            let mut t = Tally::default();
            for _ in 0..128 { assert!(t.enter(Part::PacketLoop,10)); }
            assert!(!t.enter(Part::Draw,12));
            for _ in 0..128 { t.leave(20); }
            assert_eq!(t.overflow,1);
            assert_eq!(t.counts[0].own,10);
        }
    }
}
pub use imp::*;

