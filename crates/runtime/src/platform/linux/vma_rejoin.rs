//! Rejoins the kernel's pieces of guest memory (`DS_VMA_REJOIN=1`; on by default on Linux with AMD graphics, `linux_main::LINUX_AMD_DEFAULTS`).
//!
//! Guest memory on AMD is views of driver-owned dma-buf chunks (`dmabuf`). Those mappings are
//! VM_PFNMAP, which the kernel never merges: every protection change inside one (write tracking
//! arms pages read-only, a write fault makes 64 KiB writable again: `gpu::resident`) cuts it for
//! good, even once its pieces have the same protection again. A play session's guest views grew
//! from ~78,000 pieces at a minute to ~217,000 at 12 minutes, 201,000 of them next to a piece of
//! the same protection (P624, 2026-12-07). Each guest mapping change (`mem::section_commit` and
//! the others, which hold every take out) cost more as they grew: 24-80 us at the start, 270-660 us
//! later, until 300-470 changes a second held everything 130-235 ms of each second (22-35 fps).
//!
//! The protection changes mark their 2 MiB block (`touched`, async-signal-safe: a ring of block
//! numbers). A thread rejoins blocks quiet for `DS_VMA_REJOIN_QUIET_MS` (default 2000): under the
//! guard mapping changes take (`resident::remap_guard_for`, which holds arming, takes and the
//! direct write faults of the range out) and the mapping table's lock (`os::with_maps`: the
//! write watch's protections), it reads the block's pieces (PROCMAP_QUERY, Linux 6.11) and maps
//! each run of adjacent pieces with the same protection, of the same chunk at consecutive offsets,
//! again as one mapping: same chunk, offset and protection, so contents and every page's state
//! stay as they were (only its page table entries go; the next access faults them in).
use parking_lot::Mutex;
use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::{AcqRel, Acquire, Relaxed, Release}};

const BLOCK_SHIFT: u32 = 21;
const RING: usize = 1 << 16;
static ON: AtomicBool = AtomicBool::new(false);
static RING_SLOTS: [AtomicU32; RING] = [const { AtomicU32::new(0) }; RING];
static HEAD: AtomicU64 = AtomicU64::new(0);
/// [blocks looked at, blocks rejoined, runs mapped again, pieces removed, us under the guard,
/// failures, ring entries lost].
static STATS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

pub fn on() -> bool {
    ON.load(Relaxed)
}

/// [blocks looked at, blocks rejoined, runs mapped again, pieces removed, us under the guard,
/// failures, ring entries lost] (`linux_main::play_counters`).
pub fn counters() -> [u64; 7] {
    STATS.each_ref().map(|v| v.load(Relaxed))
}

/// The protection of guest [a, a+n) changed: its blocks are looked at once quiet.
/// Async-signal-safe (atomics only).
#[inline]
pub fn touched(a: u64, n: u64) {
    if !ON.load(Relaxed) || n == 0 {
        return;
    }
    let (first, last) = (a >> BLOCK_SHIFT, (a + n - 1) >> BLOCK_SHIFT);
    // (Block numbers of the 8 TiB guest range fit 32 bits; 0 is an empty slot.)
    for b in first..=last.min(first + 1023) {
        let i = HEAD.fetch_add(1, AcqRel) as usize % RING;
        RING_SLOTS[i].store(b as u32 + 1, Release);
    }
}

/// Starts the thread with `DS_VMA_REJOIN=1` when guest memory is driver-owned dma-buf chunks.
pub fn init() {
    if std::env::var("DS_VMA_REJOIN").ok().as_deref() != Some("1") {
        return;
    }
    if !super::dmabuf::on() {
        crate::info!("guest memory pieces: not rejoined (DS_VMA_REJOIN=1 needs driver-owned dma-buf chunks)");
        return;
    }
    let maps = match std::fs::File::open("/proc/self/maps") {
        Ok(f) => f,
        Err(e) => {
            crate::warn!("guest memory pieces: not rejoined: /proc/self/maps: {e}");
            return;
        }
    };
    if query(maps.as_raw_fd(), crate::mem::GUEST_BASE).is_err() {
        crate::warn!("guest memory pieces: not rejoined: PROCMAP_QUERY: {} (Linux 6.11 or later)", std::io::Error::last_os_error());
        return;
    }
    let quiet_ms = env_u64("DS_VMA_REJOIN_QUIET_MS", 2000);
    let per_tick = env_u64("DS_VMA_REJOIN_BLOCKS", 64) as usize;
    ON.store(true, Release);
    crate::info!("guest memory pieces: rejoined in 2 MiB blocks quiet for {quiet_ms} ms, at most {per_tick} blocks every 250 ms (DS_VMA_REJOIN)");
    let _ = std::thread::Builder::new().name("vma-rejoin".into()).spawn(move || run(maps, quiet_ms, per_tick));
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(default)
}

fn run(maps: std::fs::File, quiet_ms: u64, per_tick: usize) {
    let fd = maps.as_raw_fd();
    let mut tail = 0u64;
    // Block -> when it was last marked.
    let mut seen: HashMap<u32, std::time::Instant> = HashMap::new();
    let mut last_count = std::time::Instant::now();
    loop {
        std::thread::sleep(std::time::Duration::from_millis(250));
        let now = std::time::Instant::now();
        let head = HEAD.load(Acquire);
        if head - tail > RING as u64 {
            STATS[6].fetch_add(head - tail - RING as u64, Relaxed);
            tail = head - RING as u64;
        }
        while tail < head {
            let b = RING_SLOTS[tail as usize % RING].swap(0, AcqRel);
            if b != 0 {
                seen.insert(b - 1, now);
            }
            tail += 1;
        }
        let quiet = std::time::Duration::from_millis(quiet_ms);
        let mut due: Vec<u32> = seen.iter().filter(|(_, t)| now.duration_since(**t) >= quiet).map(|(b, _)| *b).collect();
        due.sort_unstable();
        due.truncate(per_tick);
        for b in due {
            seen.remove(&b);
            let lo = (b as u64) << BLOCK_SHIFT;
            rejoin(fd, lo, lo + (1 << BLOCK_SHIFT));
        }
        if super::write_watch::play_telemetry() && now.duration_since(last_count) >= std::time::Duration::from_secs(60) {
            last_count = now;
            log_count();
        }
    }
}

/// The process's mapping count and its dma-buf part, in the log (diagnosis, once a minute).
fn log_count() {
    let Ok(text) = std::fs::read_to_string("/proc/self/maps") else { return };
    let (mut n, mut d) = (0u64, 0u64);
    for line in text.lines() {
        n += 1;
        if line.contains("dmabuf") {
            d += 1;
        }
    }
    let [looked, blocks, runs, removed, us, failed, lost] = counters();
    let (regions, written) = super::os::table_sizes();
    crate::info!("Linux mappings: {n} ({d} dma-buf; the mapping table {regions} regions, {written} written pages); rejoined {removed} pieces into {runs} mappings in {blocks} of {looked} blocks, {us} us under the guard, {failed} failed, {lost} marks lost");
}

#[repr(C)]
#[derive(Default)]
struct Query {
    size: u64,
    query_flags: u64,
    query_addr: u64,
    vma_start: u64,
    vma_end: u64,
    vma_flags: u64,
    vma_page_size: u64,
    vma_offset: u64,
    inode: u64,
    dev_major: u32,
    dev_minor: u32,
    vma_name_size: u32,
    build_id_size: u32,
    vma_name_addr: u64,
    build_id_addr: u64,
}
const COVERING_OR_NEXT: u64 = 0x10;
const VMA_READABLE: u64 = 1;
const VMA_WRITABLE: u64 = 2;
const VMA_EXECUTABLE: u64 = 4;
const VMA_SHARED: u64 = 8;
/// _IOWR('f', 17, struct procmap_query)
const PROCMAP_QUERY: libc::c_ulong = ((3u64 << 30) | ((std::mem::size_of::<Query>() as u64) << 16) | ((b'f' as u64) << 8) | 17) as libc::c_ulong;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Piece {
    start: u64,
    end: u64,
    flags: u64,
    offset: u64,
    inode: u64,
    dev: (u32, u32),
}

fn query(fd: i32, addr: u64) -> Result<Piece, ()> {
    let mut q = Query { size: std::mem::size_of::<Query>() as u64, query_flags: COVERING_OR_NEXT, query_addr: addr, ..Default::default() };
    if unsafe { libc::ioctl(fd, PROCMAP_QUERY, &mut q) } != 0 {
        return Err(());
    }
    Ok(Piece { start: q.vma_start, end: q.vma_end, flags: q.vma_flags, offset: q.vma_offset, inode: q.inode, dev: (q.dev_major, q.dev_minor) })
}

/// The kernel's pieces overlapping [lo, hi), whole (the first and last may reach outside).
fn pieces(fd: i32, lo: u64, hi: u64) -> Vec<Piece> {
    let mut out = Vec::new();
    let mut a = lo;
    while a < hi {
        let Ok(p) = query(fd, a) else { break };
        if p.start >= hi || p.end <= a {
            break;
        }
        out.push(p);
        a = p.end;
        if out.len() > 4096 {
            break;
        }
    }
    out
}

/// Whether `b` continues `a` as one mapping would: adjacent, shared, same protection, same file
/// at the next offset.
fn joins(a: &Piece, b: &Piece) -> bool {
    a.end == b.start
        && a.flags & VMA_SHARED != 0
        && a.flags == b.flags
        && a.flags & VMA_EXECUTABLE == 0
        && a.inode == b.inode
        && a.dev == b.dev
        && a.offset.wrapping_add(a.end - a.start) == b.offset
}

/// Runs of two or more joinable pieces, as index ranges.
fn runs(ps: &[Piece]) -> Vec<std::ops::Range<usize>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < ps.len() {
        let mut j = i + 1;
        while j < ps.len() && joins(&ps[j - 1], &ps[j]) {
            j += 1;
        }
        if j - i >= 2 {
            out.push(i..j);
        }
        i = j;
    }
    out
}

fn prot_of(flags: u64) -> i32 {
    (if flags & VMA_READABLE != 0 { libc::PROT_READ } else { 0 }) | if flags & VMA_WRITABLE != 0 { libc::PROT_WRITE } else { 0 }
}

/// Rejoins the runs of block [lo, hi): looked at without locks first, then again under the
/// guard, where nothing changes protections, and mapped again.
fn rejoin(fd: i32, lo: u64, hi: u64) {
    STATS[0].fetch_add(1, Relaxed);
    let before = pieces(fd, lo, hi);
    if runs(&before).is_empty() {
        return;
    }
    let (elo, ehi) = (before[0].start.max(crate::mem::GUEST_BASE), before[before.len() - 1].end.min(crate::mem::GUEST_END));
    if ehi <= elo {
        return;
    }
    let t = std::time::Instant::now();
    let _guard = crate::gpu::resident::remap_guard_for(elo, ehi - elo);
    super::os::with_maps(|| {
        let now = pieces(fd, elo, ehi);
        // (Only pieces wholly inside the guarded range.)
        let inside: Vec<Piece> = now.into_iter().filter(|p| p.start >= elo && p.end <= ehi).collect();
        let mut done = false;
        for r in runs(&inside) {
            let run = &inside[r.clone()];
            let (a, e) = (run[0].start, run[run.len() - 1].end);
            // The chunk and its offset, through the views (`dmabuf::resolve`: one chunk, and the
            // views' section offsets consecutive over the run).
            let Some((_, cfd, coff, _)) = super::dmabuf::resolve(a, e - a) else { continue };
            let prot = prot_of(run[0].flags);
            let p = unsafe { libc::mmap(a as *mut _, (e - a) as usize, prot, libc::MAP_SHARED | libc::MAP_FIXED, cfd, coff as i64) };
            if p == libc::MAP_FAILED {
                let err = std::io::Error::last_os_error();
                STATS[5].fetch_add(1, Relaxed);
                // (A failed MAP_FIXED may have unmapped the range: the pieces go back as they were.)
                for q in run {
                    let off = coff + (q.start - a);
                    let r = unsafe { libc::mmap(q.start as *mut _, (q.end - q.start) as usize, prot_of(q.flags), libc::MAP_SHARED | libc::MAP_FIXED, cfd, off as i64) };
                    if r == libc::MAP_FAILED {
                        crate::fatal_exit(1, &format!("guest memory pieces: restoring {:#x}..{:#x} after a failed rejoin of {a:#x}..{e:#x} ({err}): {}", q.start, q.end, std::io::Error::last_os_error()));
                    }
                }
                static LOGGED: AtomicU64 = AtomicU64::new(0);
                if LOGGED.fetch_add(1, Relaxed) < 16 {
                    crate::warn!("guest memory pieces: rejoining {a:#x}..{e:#x} ({} pieces): {err}; restored", run.len());
                }
                continue;
            }
            STATS[2].fetch_add(1, Relaxed);
            STATS[3].fetch_add(run.len() as u64 - 1, Relaxed);
            done = true;
        }
        if done {
            STATS[1].fetch_add(1, Relaxed);
        }
    });
    STATS[4].fetch_add(t.elapsed().as_micros() as u64, Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(start: u64, end: u64, flags: u64, offset: u64) -> Piece {
        Piece { start, end, flags, offset, inode: 7, dev: (0, 9) }
    }

    #[test]
    fn runs_join_adjacent_pieces_of_one_protection_and_consecutive_offsets() {
        let rw = VMA_READABLE | VMA_WRITABLE | VMA_SHARED;
        let ro = VMA_READABLE | VMA_SHARED;
        let ps = [
            p(0x1000, 0x2000, rw, 0x100000),
            p(0x2000, 0x4000, rw, 0x101000),
            p(0x4000, 0x5000, ro, 0x103000),
            p(0x5000, 0x6000, ro, 0x104000),
            p(0x6000, 0x7000, ro, 0x105000),
            // (A gap in the offsets: another view.)
            p(0x7000, 0x8000, ro, 0x900000),
            // (Not adjacent.)
            p(0x9000, 0xa000, ro, 0x902000),
        ];
        assert_eq!(runs(&ps), vec![0..2, 2..5]);
        let private = [p(0x1000, 0x2000, VMA_READABLE, 0), p(0x2000, 0x3000, VMA_READABLE, 0x1000)];
        assert!(runs(&private).is_empty());
    }

    #[test]
    fn procmap_query_reads_this_process_s_mappings() {
        let f = std::fs::File::open("/proc/self/maps").unwrap();
        let len = 64 * 4096;
        let a = unsafe { libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS, -1, 0) } as u64;
        assert_ne!(a as *mut libc::c_void, libc::MAP_FAILED);
        unsafe { libc::mprotect((a + 4096 * 8) as _, 4096 * 8, libc::PROT_READ) };
        let ps = pieces(f.as_raw_fd(), a, a + len as u64);
        assert!(ps.len() >= 3, "{ps:?}");
        assert!(ps.iter().any(|q| q.start == a + 4096 * 8 && q.end == a + 4096 * 16 && q.flags & VMA_WRITABLE == 0));
        unsafe { libc::munmap(a as _, len) };
    }
}
