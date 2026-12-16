//! The guest page table of GPU-resolved chains (RENDERER.md "GPU-resolved
//! item passes"; `rdna::translate::Spec::gpu_loads`, `gpu_res`): per 4 KiB
//! guest page of [PT_BASE, PT_END) a u64, the device address where the
//! page's contents are for the GPU, 0 where the table maps nothing (shaders
//! read 0 there). The entries are the import windows of guest memory
//! (`exec::import_span`): mapped when a window is imported, cleared when it
//! is dropped after a remap.
//!
//! Updates are queued (`map`, `unmap`) and copied into the table by a command
//! buffer submitted on the main queue right before the next batch
//! (`submit_pending`, from `exec::submit_batch`, which runs in sequence
//! order): a batch queued after an update sees it, as does every later one.
//! Batches dropped from the table's windows still run against the old
//! windows' memory, which stays until no batch can use it (`exec`'s
//! graveyard).

use crate::gpu::vk::FreeTracked as _;
use super::vk::{ctx, Ctx};
use ash::vk;
use parking_lot::Mutex;
use rdna::translate::{PT_BASE, PT_END, PT_FEEDBACK, PT_PAGE_SHIFT};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const PAGE: u64 = 1 << PT_PAGE_SHIFT;
const PAGES: u64 = (PT_END - PT_BASE) >> PT_PAGE_SHIFT;
/// The table's size (8 bytes per page), then the feedback words' address.
pub const BYTES: u64 = PAGES * 8 + 256;

struct Table {
    buf: vk::Buffer,
    va: u64,
    /// The feedback words (host visible: `PT_FEEDBACK`).
    feedback: *mut u32,
}

unsafe impl Send for Table {}
unsafe impl Sync for Table {}

/// The table, once made (None: device addresses unavailable or it failed).
static TABLE: std::sync::OnceLock<Option<Table>> = std::sync::OnceLock::new();

/// Updates not copied into the table yet: (first page, pages, device
/// address of the first page or 0 to clear), in order.
static PENDING: Mutex<Vec<(u64, u64, u64)>> = Mutex::new(Vec::new());

/// Update submissions still running: (command buffer, fence, staging
/// buffer, its memory, its mapping, its size), freed once their fence
/// signalled (or kept as a spare, `spares_on`).
struct Flight {
    cmd: vk::CommandBuffer,
    fence: vk::Fence,
    staging: vk::Buffer,
    mem: vk::DeviceMemory,
    ptr: *mut u8,
    cap: u64,
    /// Its part of the ring (`ring_on`: start and end, counted from the ring's first use, not
    /// wrapped); None: a staging buffer of its own.
    ring: Option<(u64, u64)>,
}

unsafe impl Send for Flight {}

struct Updater {
    pool: vk::CommandPool,
    flights: Vec<Flight>,
    /// Finished flights kept for reuse (fence reset).
    spares: Vec<Flight>,
    /// The ring (`ring_on`) and the command buffers and fences its updates reuse.
    ring: Option<Ring>,
    cmds: Vec<(vk::CommandBuffer, vk::Fence)>,
}

/// One host buffer of RING_BYTES the updates' entries are written into in turn (`ring_on`).
struct Ring {
    buf: vk::Buffer,
    ptr: *mut u8,
    /// Where the next update goes, counted from the first (not wrapped).
    head: u64,
}
unsafe impl Send for Ring {}

/// `DS_PT_RING` (default on with AMD on Linux, `set_ring_default`; `0` off, `1` on): the
/// updates' entries go into one host ring of RING_BYTES made with the table, recorded into
/// command buffers and fences kept for reuse (RING_CMDS made with it), instead of a staging
/// buffer, command buffer and fence of each update's own (or a spare's, `spares_on`). An update
/// the ring has no room for takes that way still. On the Steam machine (RX 9060 XT, RADV,
/// P566, 2026-12-07) the walk's updates found the eight spares in flight behind the GPU and
/// made staging buffers: 3.4-5.0 ms for 128-11,120 bytes, 21 ms for 394,176, the submission
/// thread held meanwhile (a 14 ms one in the um-tl8 timeline left every queue waiting).
static RING_DEFAULT: AtomicBool = AtomicBool::new(false);

/// The ring is on by default (AMD on Linux: `vk::Ctx::new`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn set_ring_default() {
    RING_DEFAULT.store(true, Ordering::Relaxed);
}

fn ring_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| match std::env::var("DS_PT_RING").ok().as_deref().map(str::trim) {
        Some("0") => false,
        Some("1") => true,
        _ => RING_DEFAULT.load(Ordering::Relaxed),
    })
}

/// The ring's size, and the command buffers and fences made with it.
const RING_BYTES: u64 = 16 << 20;
const RING_CMDS: usize = 16;
/// Updates written into the ring, and those it had no room for.
static RING_STATS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Where in the ring an update of `bytes` goes (counted from the first, not wrapped; it does
/// not straddle the ring's end), if the room since the oldest update still running holds it.
fn ring_take(flights: &[Flight], ring: &Ring, bytes: u64) -> Option<u64> {
    let need = bytes.next_multiple_of(256);
    if need > RING_BYTES {
        return None;
    }
    let pos = ring.head % RING_BYTES;
    let start = if pos + need > RING_BYTES { ring.head + (RING_BYTES - pos) } else { ring.head };
    // (With none running the whole ring is free.)
    let tail = flights.iter().filter_map(|f| f.ring.map(|r| r.0)).min().unwrap_or(start);
    (start + need - tail <= RING_BYTES).then_some(start)
}

static UPDATER: Mutex<Option<Updater>> = Mutex::new(None);

/// Pages mapped and cleared, update submissions and the bytes they copied.
static STATS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
/// Update submissions that reused a spare, that made a staging buffer.
static SPARE_STATS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// `DS_PT_SPARES` (default on; `0`: off): an update's staging buffer, command
/// buffer and fence are kept once it finished and reused by a later update,
/// instead of each update allocating and freeing its own. The desktop's walk
/// (Windows, RTX 4090, um23p-ft1): the fresh range's page-table updates come
/// while `gpu-importahead` imports it, 16 MiB at a time with 4-5 ms in the
/// driver each, back to back; the update's `vkAllocateMemory` for its
/// staging buffer waited 5.4 and 9.9 ms for those imports (each wait ending
/// within 0.3 ms of an import's end), then its one-off `vkQueueSubmit2` 9.4 ms
/// more, while the GPU idled 19 ms twice (61 and 52 ms frames).
fn spares_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("DS_PT_SPARES").ok().as_deref() != Some("0"))
}
/// Spares kept at most, and the smallest staging buffer made (so most
/// updates fit any spare).
const MAX_SPARES: usize = 8;
const MIN_STAGING: u64 = 64 << 10;
/// Staging buffers larger than this are freed, not kept.
const MAX_SPARE_STAGING: u64 = 4 << 20;

fn table() -> Option<&'static Table> {
    TABLE
        .get_or_init(|| {
            let c = ctx();
            if !c.device_addresses {
                crate::warn!("gpu: guest page table: no device addresses");
                return None;
            }
            let usage = vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST;
            let (buf, _mem, va) = match c.device_buffer_addressed(BYTES, usage) {
                Ok(x) => x,
                Err(e) => {
                    crate::warn!("gpu: guest page table ({} MiB): {e}", BYTES >> 20);
                    return None;
                }
            };
            let (_fbuf, _fmem, fptr) = match c.host_buffer(64, vk::BufferUsageFlags::STORAGE_BUFFER) {
                Ok(x) => x,
                Err(e) => {
                    crate::warn!("gpu: guest page table feedback: {e}");
                    return None;
                }
            };
            unsafe { std::ptr::write_bytes(fptr, 0, 64) };
            let fva = c.buffer_address(_fbuf);
            // Cleared once (no page mapped).
            unsafe {
                let pool = c.device.create_command_pool(&vk::CommandPoolCreateInfo::default().queue_family_index(c.queue_family), None).ok()?;
                let cmd = c.device.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(pool).command_buffer_count(1)).ok()?[0];
                let fence = c.device.create_fence(&vk::FenceCreateInfo::default(), None).ok()?;
                c.device.begin_command_buffer(cmd, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT)).ok();
                c.device.cmd_fill_buffer(cmd, buf, 0, vk::WHOLE_SIZE, 0);
                let mb = vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::TRANSFER_WRITE).dst_access_mask(vk::AccessFlags::TRANSFER_WRITE);
                c.device.cmd_pipeline_barrier(cmd, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[mb], &[], &[]);
                c.device.cmd_update_buffer(cmd, buf, PT_FEEDBACK, &fva.to_le_bytes());
                c.device.end_command_buffer(cmd).ok();
                if c.submit(cmd, &[], &[], fence).is_ok() {
                    c.device.wait_for_fences(&[fence], true, u64::MAX).ok();
                }
                c.device.destroy_fence(fence, None);
                c.device.destroy_command_pool(pool, None);
            }
            crate::info!("gpu: guest page table made ({} MiB for {:#x}..{:#x}, {} KiB pages)", BYTES >> 20, PT_BASE, PT_END, PAGE >> 10);
            Some(Table { buf, va, feedback: fptr as *mut u32 })
        })
        .as_ref()
        .inspect(|_| {
            // The imports made before the table: mapped once.
            if !SYNCED.swap(true, Ordering::AcqRel) {
                super::exec::map_imports_into_table();
            }
        })
}

/// The imports made before the table are mapped (`table`).
static SYNCED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The table's device address (0: none), made on first use.
pub fn address() -> u64 {
    table().map_or(0, |t| t.va)
}

/// Whether the table exists (no side effect).
pub fn made() -> bool {
    TABLE.get().is_some_and(|t| t.is_some())
}

/// The table's buffer, made on first use (front end 2's self-test writes an
/// entry of its own and clears it again).
pub(super) fn buffer() -> Option<vk::Buffer> {
    table().map(|t| t.buf)
}

/// The pages of guest [guest, guest+len) clipped to the table: (first page,
/// pages, the clipped range's start).
fn pages(guest: u64, len: u64) -> Option<(u64, u64, u64)> {
    let lo = guest.max(PT_BASE) & !(PAGE - 1);
    let hi = guest.saturating_add(len).min(PT_END).next_multiple_of(PAGE);
    (hi > lo).then(|| ((lo - PT_BASE) >> PT_PAGE_SHIFT, (hi - lo) >> PT_PAGE_SHIFT, lo))
}

/// Guest [guest, guest+len) is at device address `dev` (its first byte)
/// from the next batch on; the range's pages are whole pages of it.
pub fn map(guest: u64, len: u64, dev: u64) {
    if !made() || dev == 0 {
        return;
    }
    let Some((first, n, lo)) = pages(guest, len) else { return };
    // The device address of page `lo` (import windows start on a page).
    let d = dev.wrapping_add(lo.wrapping_sub(guest));
    PENDING.lock().push((first, n, d));
    STATS[0].fetch_add(n, Ordering::Relaxed);
}

/// Guest [guest, guest+len) is no longer mapped from the next batch on.
pub fn unmap(guest: u64, len: u64) {
    if !made() {
        return;
    }
    let Some((first, n, _)) = pages(guest, len) else { return };
    let mut p = PENDING.lock();
    p.push((first, n, 0));
    super::dmempool::note(first, n, false);
    drop(p);
    STATS[1].fetch_add(n, Ordering::Relaxed);
}

/// Clears guest [guest, guest+len) and maps `maps` (guest, bytes, device
/// address) over it as one update: a batch submitted between a clear and
/// its maps would read nothing there. (`dmempool::repoint`.)
pub(super) fn repoint(guest: u64, len: u64, maps: &[(u64, u64, u64)]) {
    if !made() {
        return;
    }
    let mut p = PENDING.lock();
    if len > 0 {
        if let Some((first, n, _)) = pages(guest, len) {
            p.push((first, n, 0));
            super::dmempool::note(first, n, false);
            STATS[1].fetch_add(n, Ordering::Relaxed);
        }
    }
    for &(g, l, dev) in maps {
        if let Some((first, n, lo)) = pages(g, l) {
            p.push((first, n, dev.wrapping_add(lo.wrapping_sub(g))));
            super::dmempool::note(first, n, true);
            STATS[0].fetch_add(n, Ordering::Relaxed);
        }
    }
}

/// Copies the queued updates into the table on the main queue, before the
/// batch about to be submitted (called in sequence order, `submit_batch`),
/// after batch `cwait` of the compute family's queue (ordered async
/// compute: its shaders read the old entries; 0: none).
pub(super) fn submit_pending(c: &Ctx, cwait: u64) -> Result<(), String> {
    let _trace = super::timeline::section("submit pagetable");
    if !made() {
        return Ok(());
    }
    let t0 = std::time::Instant::now();
    let runs = std::mem::take(&mut *PENDING.lock());
    if runs.is_empty() {
        return Ok(());
    }
    let t = table().ok_or("no page table")?;
    let mut u = UPDATER.lock();
    // (Phases of a long update, logged: `slow_log`.)
    let mut marks = [std::time::Duration::ZERO; 5];
    marks[0] = t0.elapsed();
    let up = match u.as_mut() {
        Some(x) => x,
        None => {
            let pool = unsafe { c.device.create_command_pool(&vk::CommandPoolCreateInfo::default().queue_family_index(c.queue_family).flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER), None) }.map_err(|e| format!("page table pool: {e}"))?;
            // The ring and its command buffers and fences, made once (`ring_on`).
            let (ring, cmds) = if ring_on() {
                match c.host_buffer(RING_BYTES, vk::BufferUsageFlags::TRANSFER_SRC) {
                    Ok((buf, _mem, ptr)) => {
                        // Touched whole now, at the table's making: a fresh buffer's first writes
                        // fault page by page (P566: 3.9 ms writing 2,880 bytes into one).
                        unsafe { std::ptr::write_bytes(ptr, 0, RING_BYTES as usize) };
                        let mut cmds = Vec::with_capacity(RING_CMDS);
                        let bufs = unsafe { c.device.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(pool).command_buffer_count(RING_CMDS as u32)) }.unwrap_or_default();
                        for cmd in bufs {
                            match unsafe { c.device.create_fence(&vk::FenceCreateInfo::default(), None) } {
                                Ok(fence) => cmds.push((cmd, fence)),
                                Err(_) => unsafe { c.device.free_command_buffers(pool, &[cmd]) },
                            }
                        }
                        crate::info!("gpu: page table updates through a ring of {} MiB with {} command buffers kept (`DS_PT_RING=0` off)", RING_BYTES >> 20, cmds.len());
                        (Some(Ring { buf, ptr, head: 0 }), cmds)
                    }
                    Err(e) => {
                        crate::warn!("gpu: page table update ring: {e}; staging buffers of their own");
                        (None, Vec::new())
                    }
                }
            } else {
                (None, Vec::new())
            };
            u.insert(Updater { pool, flights: Vec::new(), spares: Vec::new(), ring, cmds })
        }
    };
    // Earlier updates that completed: kept as spares (`spares_on`), else
    // freed.
    let spares = spares_on();
    let mut finished = Vec::new();
    up.flights.retain(|f| {
        let done = unsafe { c.device.get_fence_status(f.fence) }.unwrap_or(false);
        if done {
            finished.push(Flight { ..*f });
        }
        !done
    });
    for f in finished {
        // (A ring update's command buffer and fence are kept; its part of the ring is free once
        // no earlier update runs, `ring_take`.)
        if f.ring.is_some() {
            if unsafe { c.device.reset_fences(&[f.fence]) }.is_ok() {
                up.cmds.push((f.cmd, f.fence));
            } else {
                unsafe {
                    c.device.destroy_fence(f.fence, None);
                    c.device.free_command_buffers(up.pool, &[f.cmd]);
                }
            }
            continue;
        }
        if spares && f.cap <= MAX_SPARE_STAGING && up.spares.len() < MAX_SPARES && unsafe { c.device.reset_fences(&[f.fence]) }.is_ok() {
            up.spares.push(f);
            continue;
        }
        unsafe {
            c.device.destroy_fence(f.fence, None);
            c.device.free_command_buffers(up.pool, &[f.cmd]);
            c.device.destroy_buffer(f.staging, None);
            c.device.free_tracked(f.mem, None);
        }
    }
    marks[1] = t0.elapsed();
    let total: u64 = runs.iter().map(|r| r.1).sum();
    let bytes = (total * 8).max(8);
    // The ring's room (`ring_on`), else the smallest spare that holds the update, else a new
    // staging buffer, command buffer and fence.
    let in_ring = up.ring.as_ref().and_then(|r| ring_take(&up.flights, r, bytes));
    if up.ring.is_some() {
        RING_STATS[in_ring.is_none() as usize].fetch_add(1, Ordering::Relaxed);
    }
    let spare = if in_ring.is_some() { None } else { up.spares.iter().enumerate().filter(|(_, f)| f.cap >= bytes).min_by_key(|(_, f)| f.cap).map(|(k, _)| k).map(|k| up.spares.swap_remove(k)) };
    let had_spare = spare.is_some();
    let mut base = 0u64;
    let (cmd, fence, staging, mem, ptr, cap) = match (in_ring, spare) {
        (Some(start), _) => {
            let r = up.ring.as_mut().expect("ring");
            r.head = start + bytes.next_multiple_of(256);
            base = start % RING_BYTES;
            let (cmd, fence) = match up.cmds.pop() {
                Some(x) => x,
                None => {
                    let cmd = unsafe { c.device.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(up.pool).command_buffer_count(1)) }.map_err(|e| format!("page table command buffer: {e}"))?[0];
                    let fence = unsafe { c.device.create_fence(&vk::FenceCreateInfo::default(), None) }.map_err(|e| format!("page table fence: {e}"))?;
                    (cmd, fence)
                }
            };
            (cmd, fence, r.buf, vk::DeviceMemory::null(), unsafe { r.ptr.add(base as usize) }, 0)
        }
        (None, Some(f)) => {
            SPARE_STATS[0].fetch_add(1, Ordering::Relaxed);
            (f.cmd, f.fence, f.staging, f.mem, f.ptr, f.cap)
        }
        (None, None) => {
            let cap = if spares { bytes.next_power_of_two().max(MIN_STAGING) } else { bytes };
            let (staging, mem, ptr) = c.host_buffer(cap, vk::BufferUsageFlags::TRANSFER_SRC)?;
            let cmd = unsafe { c.device.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(up.pool).command_buffer_count(1)) }.map_err(|e| format!("page table command buffer: {e}"))?[0];
            let fence = unsafe { c.device.create_fence(&vk::FenceCreateInfo::default(), None) }.map_err(|e| format!("page table fence: {e}"))?;
            SPARE_STATS[1].fetch_add(1, Ordering::Relaxed);
            (cmd, fence, staging, mem, ptr, cap)
        }
    };
    let kind = if in_ring.is_some() { "the ring" } else if had_spare { "a spare" } else { "made" };
    marks[2] = t0.elapsed();
    let mut regions = Vec::with_capacity(runs.len());
    let mut at = 0u64;
    unsafe {
        let words = ptr as *mut u64;
        for &(first, n, dev) in &runs {
            for k in 0..n {
                words.add((at + k) as usize).write(if dev == 0 { 0 } else { dev + k * PAGE });
            }
            regions.push(vk::BufferCopy { src_offset: base + at * 8, dst_offset: first * 8, size: n * 8 });
            at += n;
        }
    }
    unsafe {
        marks[3] = t0.elapsed();
        c.device.begin_command_buffer(cmd, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT)).ok();
        // Later runs of the same pages win: copies in order, each behind
        // the last when they overlap (rare: a window dropped and imported
        // again before a batch).
        let mut done: Vec<(u64, u64)> = Vec::new();
        for r in &regions {
            let (a, b) = (r.dst_offset, r.dst_offset + r.size);
            if done.iter().any(|&(x, y)| x < b && a < y) {
                let mb = vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::TRANSFER_WRITE).dst_access_mask(vk::AccessFlags::TRANSFER_WRITE);
                c.device.cmd_pipeline_barrier(cmd, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[mb], &[], &[]);
                done.clear();
            }
            c.device.cmd_copy_buffer(cmd, staging, t.buf, std::slice::from_ref(r));
            done.push((a, b));
        }
        let mb = vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::TRANSFER_WRITE).dst_access_mask(vk::AccessFlags::MEMORY_READ);
        c.device.cmd_pipeline_barrier(cmd, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::ALL_COMMANDS, vk::DependencyFlags::empty(), &[mb], &[], &[]);
        c.device.end_command_buffer(cmd).ok();
    }
    marks[4] = t0.elapsed();
    match &c.compute {
        Some(q) if cwait > c.batch_value_c() => c.submit_timeline(false, &[cmd], &[(q.batches, cwait, vk::PipelineStageFlags2::ALL_COMMANDS)], &[], fence)?,
        _ => c.submit(cmd, &[], &[], fence)?,
    }
    slow_log(t0.elapsed(), &marks, runs.len(), total, bytes, kind, up.flights.len());
    up.flights.push(Flight { cmd, fence, staging, mem, ptr, cap, ring: in_ring.map(|s| (s, s + bytes.next_multiple_of(256))) });
    STATS[2].fetch_add(1, Ordering::Relaxed);
    STATS[3].fetch_add(bytes, Ordering::Relaxed);
    Ok(())
}

/// An update that held the submission thread 2 ms or more, logged (the first 50) with its
/// phases: the locks, the finished updates' sweep, the staging buffer (a spare or made), the
/// entries written, the copies recorded, the submission. One took 14 ms in the backdrop stretch
/// (um-tl8 timeline, P565, 2026-12-07): the graphics CP waited 12 ms for a batch slot behind it.
fn slow_log(total: std::time::Duration, marks: &[std::time::Duration; 5], runs: usize, pages: u64, bytes: u64, kind: &str, flights: usize) {
    static LOGGED: AtomicU64 = AtomicU64::new(0);
    if total < std::time::Duration::from_millis(2) || LOGGED.fetch_add(1, Ordering::Relaxed) >= 50 {
        return;
    }
    let ms = |d: std::time::Duration| d.as_secs_f64() * 1e3;
    crate::info!(
        "gpu: page table update took {:.2} ms ({runs} runs, {pages} pages, {bytes} bytes, staging {}; {flights} in flight): locks {:.2}, sweep {:.2}, staging {:.2}, entries {:.2}, copies {:.2}, submission {:.2}",
        ms(total),
        kind,
        ms(marks[0]),
        ms(marks[1] - marks[0]),
        ms(marks[2] - marks[1]),
        ms(marks[3] - marks[2]),
        ms(marks[4] - marks[3]),
        ms(total - marks[4])
    );
}

/// Reads through unmapped pages the shaders counted, and the last one's
/// guest address.
pub fn misses() -> (u32, u64) {
    let Some(t) = TABLE.get().and_then(|t| t.as_ref()) else { return (0, 0) };
    // SAFETY: host-visible words the shaders update atomically.
    unsafe {
        let n = std::ptr::read_volatile(t.feedback);
        let lo = std::ptr::read_volatile(t.feedback.add(2)) as u64;
        let hi = std::ptr::read_volatile(t.feedback.add(3)) as u64;
        (n, lo | hi << 32)
    }
}

/// Diagnosis: the table's entry for guest page `guest` as the GPU sees it
/// (a synchronous copy into host memory).
pub fn read_entry(guest: u64) -> Option<u64> {
    let t = TABLE.get()?.as_ref()?;
    if !(PT_BASE..PT_END).contains(&guest) {
        return None;
    }
    let c = ctx();
    let page = (guest - PT_BASE) >> PT_PAGE_SHIFT;
    unsafe {
        let (hb, hm, hp) = c.host_buffer(8, vk::BufferUsageFlags::TRANSFER_DST).ok()?;
        let pool = c.device.create_command_pool(&vk::CommandPoolCreateInfo::default().queue_family_index(c.queue_family), None).ok()?;
        let cmd = c.device.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(pool).command_buffer_count(1)).ok()?[0];
        let fence = c.device.create_fence(&vk::FenceCreateInfo::default(), None).ok()?;
        c.device.begin_command_buffer(cmd, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT)).ok();
        let mb = vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::MEMORY_WRITE).dst_access_mask(vk::AccessFlags::TRANSFER_READ);
        c.device.cmd_pipeline_barrier(cmd, vk::PipelineStageFlags::ALL_COMMANDS, vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[mb], &[], &[]);
        c.device.cmd_copy_buffer(cmd, t.buf, hb, &[vk::BufferCopy { src_offset: page * 8, dst_offset: 0, size: 8 }]);
        c.device.end_command_buffer(cmd).ok();
        let ok = c.submit(cmd, &[], &[], fence).is_ok() && c.device.wait_for_fences(&[fence], true, 2_000_000_000).is_ok();
        let v = std::ptr::read_volatile(hp as *const u64);
        c.device.destroy_fence(fence, None);
        c.device.destroy_command_pool(pool, None);
        c.device.destroy_buffer(hb, None);
        c.device.free_tracked(hm, None);
        ok.then_some(v)
    }
}

/// Status line ("" before the table is made).
pub fn status() -> String {
    if !made() {
        return String::new();
    }
    let (n, last) = misses();
    let why = if n > 0 {
        let e = read_entry(last).map_or("unread".to_string(), |v| format!("{v:#x}"));
        let w = super::exec::window_of(last).map_or("none".to_string(), |(a, b, va)| format!("{a:#x}..{b:#x} at {va:#x}"));
        format!(" (its entry now {e}, import window {w})")
    } else {
        String::new()
    };
    format!(
        "    guest page table: {} pages mapped, {} cleared, {} update submissions ({} KiB; {} through the ring, {} it had no room for, `DS_PT_RING`; {} on spares, {} staging buffers made, `DS_PT_SPARES`), windows imported again right after a drop {} ({} ms), left to their next use for being cold {}; imports dropped for being cold while the host heap ran short {} ({} MiB, {} passes); shader reads through unmapped pages {n} (last {last:#x}{why})\n",
        STATS[0].load(Ordering::Relaxed),
        STATS[1].load(Ordering::Relaxed),
        STATS[2].load(Ordering::Relaxed),
        STATS[3].load(Ordering::Relaxed) >> 10,
        RING_STATS[0].load(Ordering::Relaxed),
        RING_STATS[1].load(Ordering::Relaxed),
        SPARE_STATS[0].load(Ordering::Relaxed),
        SPARE_STATS[1].load(Ordering::Relaxed),
        super::exec::REIMPORTS.load(Ordering::Relaxed),
        super::exec::REIMPORT_NS.load(Ordering::Relaxed) / 1_000_000,
        super::exec::REIMPORTS_SKIPPED.load(Ordering::Relaxed),
        super::exec::COLD_EVICTED[0].load(Ordering::Relaxed),
        super::exec::COLD_EVICTED[1].load(Ordering::Relaxed) >> 20,
        super::exec::COLD_EVICTED[2].load(Ordering::Relaxed)
    )
}
