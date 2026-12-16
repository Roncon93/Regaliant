//! Linux implementations of the small host API surface used by the shared renderer.
//! Names retain the legacy call sites; Windows reexports the original windows-sys APIs.
//! Memory replacement is restricted to reservations owned by this module.
#![allow(non_snake_case, non_camel_case_types, non_upper_case_globals)]
use parking_lot::Mutex;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::c_void;

/// Time spent in the kernel's mapping calls (mmap, munmap, mprotect, madvise) by this thread, in ns
/// (`take_kernel_ns`): what part of a mapping change's hold under `resident::remap_guard_for` is
/// the kernel's (2026-12-07: the hold grew from ~30 to 200-330 us a change over an hour of play
/// with the mapping table and the import list no longer walked whole, P627).
thread_local! {
    static KERNEL_NS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[inline]
fn kernel_timed<R>(f: impl FnOnce() -> R) -> R {
    let t = std::time::Instant::now();
    let r = f();
    let ns = t.elapsed().as_nanos() as u64;
    KERNEL_NS.with(|c| c.set(c.get().wrapping_add(ns)));
    r
}

/// This thread's time in the kernel's mapping calls since the last call (ns).
pub(crate) fn take_kernel_ns() -> u64 {
    KERNEL_NS.with(|c| c.replace(0))
}

pub(crate) unsafe fn k_mmap(a: *mut c_void, n: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut c_void {
    kernel_timed(|| unsafe { libc::mmap(a, n, prot, flags, fd, off) })
}
pub(crate) unsafe fn k_munmap(a: *mut c_void, n: usize) -> i32 {
    kernel_timed(|| unsafe { libc::munmap(a, n) })
}
pub(crate) unsafe fn k_mprotect(a: *mut c_void, n: usize, prot: i32) -> i32 {
    kernel_timed(|| unsafe { libc::mprotect(a, n, prot) })
}
pub(crate) unsafe fn k_madvise(a: *mut c_void, n: usize, advice: i32) -> i32 {
    kernel_timed(|| unsafe { libc::madvise(a, n, advice) })
}
pub type HANDLE = *mut c_void;
pub const INVALID_HANDLE_VALUE: HANDLE = -1isize as HANDLE;
pub const MEM_COMMIT: u32 = 0x1000;
pub const MEM_RESERVE: u32 = 0x2000;
pub const MEM_DECOMMIT: u32 = 0x4000;
pub const MEM_RELEASE: u32 = 0x8000;
pub const MEM_FREE: u32 = 0x10000;
pub const MEM_PRIVATE: u32 = 0x20000;
pub const MEM_MAPPED: u32 = 0x40000;
pub const MEM_IMAGE: u32 = 0x1000000;
pub const MEM_WRITE_WATCH: u32 = 0x200000;
pub const MEM_RESERVE_PLACEHOLDER: u32 = 0x40000;
pub const MEM_REPLACE_PLACEHOLDER: u32 = 0x4000;
pub const MEM_PRESERVE_PLACEHOLDER: u32 = 2;
pub const MEM_COALESCE_PLACEHOLDERS: u32 = 1;
pub const SEC_RESERVE: u32 = 0x4000000;
pub const PAGE_NOACCESS: u32 = 1;
pub const PAGE_READONLY: u32 = 2;
pub const PAGE_READWRITE: u32 = 4;
pub const PAGE_WRITECOPY: u32 = 8;
pub const PAGE_EXECUTE: u32 = 0x10;
pub const PAGE_EXECUTE_READ: u32 = 0x20;
pub const PAGE_EXECUTE_READWRITE: u32 = 0x40;
pub const PAGE_EXECUTE_WRITECOPY: u32 = 0x80;
pub const PAGE_GUARD: u32 = 0x100;
const PAGE: usize = 4096;
fn prot(p: u32) -> i32 {
    match p & 0xff {
        PAGE_READONLY => libc::PROT_READ,
        PAGE_READWRITE | PAGE_WRITECOPY => 3,
        PAGE_EXECUTE => libc::PROT_EXEC,
        PAGE_EXECUTE_READ => 5,
        PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY => 7,
        _ => 0,
    }
}
fn writable(p: u32) -> bool {
    prot(p) & libc::PROT_WRITE != 0
}
/// The host protection of a page of a region: watched pages lose `PROT_WRITE` (their first
/// write faults and is recorded) unless the kernel write watch tracks them (`kww`).
fn host_prot(protection: u32, watch: bool) -> i32 {
    if watch && super::kww::get().is_none() {
        prot(protection) & !libc::PROT_WRITE
    } else {
        prot(protection)
    }
}
/// After [a, e) of a watched region was committed with `protection`: the kernel write watch
/// registers and write-protects it (no page of it reads as written). False on failure.
fn kww_committed(a: usize, e: usize, protection: u32) -> bool {
    match super::kww::get() {
        Some(k) if prot(protection) != 0 => k.protect(a, e - a),
        _ => true,
    }
}
#[derive(Clone)]
struct Region {
    end: usize,
    allocation: usize,
    protection: u32,
    committed: bool,
    mapped: bool,
    watch: bool,
}
struct Maps {
    regions: BTreeMap<usize, Region>,
    dirty: BTreeSet<usize>,
    /// Each allocation base: the furthest end of any region ever given it (`own`). Every region
    /// of an allocation starts at or after its base, so [base, this) holds all of them: what
    /// finding an allocation's regions walks (`alloc_end`), not the whole table. (Placeholder
    /// splits, view unmaps and whole releases walked every region of the process until
    /// 2026-12-07: `isolate` splits twice for each new guest mapping, and with the table at
    /// ~100,000 regions late in a session each mapping change held every take ~300 us, P628.)
    extents: BTreeMap<usize, usize>,
}
static MAPS: Mutex<Maps> = Mutex::new(Maps {
    regions: BTreeMap::new(),
    dirty: BTreeSet::new(),
    extents: BTreeMap::new(),
});
impl Maps {
    /// Regions up to `end` now belong (or may) to the allocation at `base`.
    fn own(&mut self, base: usize, end: usize) {
        let e = self.extents.entry(base).or_insert(end);
        *e = (*e).max(end);
    }
    /// Where the regions of the allocation at `base` end at the latest (the table's end when
    /// none was recorded).
    fn alloc_end(&self, base: usize) -> usize {
        self.extents.get(&base).copied().unwrap_or(usize::MAX)
    }
    /// The furthest end of the regions of the allocation at `base`.
    fn alloc_max_end(&self, base: usize) -> Option<usize> {
        self.regions.range(base..self.alloc_end(base).max(base + 1)).filter(|(_, v)| v.allocation == base).map(|(_, v)| v.end).max()
    }
    fn find(&self, at: usize) -> Option<(usize, &Region)> {
        self.regions
            .range(..=at)
            .next_back()
            .filter(|(_, r)| at < r.end)
            .map(|(&a, r)| (a, r))
    }
    fn owns(&self, a: usize, end: usize) -> bool {
        let mut at = a;
        while at < end {
            let Some((_, r)) = self.find(at) else {
                return false;
            };
            at = r.end.min(end);
        }
        true
    }
    fn split(&mut self, a: usize) {
        if let Some((s, r)) = self
            .find(a)
            .filter(|(s, _)| *s < a)
            .map(|(s, r)| (s, r.clone()))
        {
            self.regions.get_mut(&s).unwrap().end = a;
            self.regions.insert(a, r);
        }
    }
    /// Forgets [a, e): only the entries inside are visited. (`retain` walked every region and
    /// written page of the process at each mapping change, under the guard every take waits
    /// for: the table grows over a session, and a change's hold with it, 41 -> 358 us in 13
    /// minutes of play on the Steam machine, P625 2026-12-07.)
    fn remove(&mut self, a: usize, e: usize) {
        self.split(a);
        self.split(e);
        let starts: Vec<usize> = self.regions.range(a..e).map(|(&s, _)| s).collect();
        for s in starts {
            self.regions.remove(&s);
        }
        self.forget_dirty(a, e);
    }
    /// The written pages of [a, e) forgotten (visiting only those).
    fn forget_dirty(&mut self, a: usize, e: usize) {
        if a >= e {
            return;
        }
        let pages: Vec<usize> = self.dirty.range(a..e).copied().collect();
        for p in pages {
            self.dirty.remove(&p);
        }
    }
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MEMORY_BASIC_INFORMATION {
    pub BaseAddress: *mut c_void,
    pub AllocationBase: *mut c_void,
    pub AllocationProtect: u32,
    pub PartitionId: u16,
    pub RegionSize: usize,
    pub State: u32,
    pub Protect: u32,
    pub Type: u32,
}
#[repr(C)]
pub struct MEMORY_MAPPED_VIEW_ADDRESS {
    pub Value: *mut c_void,
}
fn bounds(a: usize, n: usize) -> Option<(usize, usize)> {
    if n == 0 {
        return None;
    }
    let e = a.checked_add(n)?.checked_add(PAGE - 1)? & !(PAGE - 1);
    Some((a & !(PAGE - 1), e))
}
fn failure() -> *mut c_void {
    std::ptr::null_mut()
}
pub unsafe fn GetLastError() -> u32 {
    std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EINVAL) as u32
}
pub unsafe fn VirtualAlloc(
    address: *const c_void,
    size: usize,
    flags: u32,
    protection: u32,
) -> *mut c_void {
    if flags & MEM_WRITE_WATCH != 0 {
        if crate::platform::signals::ensure_installed().is_err() {
            return failure();
        }
    }
    let Some((a, e)) = bounds(address as usize, size) else {
        return failure();
    };
    let mut maps = MAPS.lock();
    let commit = flags & MEM_COMMIT != 0;
    if a != 0
        && maps.owns(a, e)
        && (flags & MEM_RESERVE == 0 || flags & MEM_REPLACE_PLACEHOLDER != 0)
    {
        maps.split(a);
        maps.split(e);
        if flags & MEM_REPLACE_PLACEHOLDER != 0 {
            for (_, r) in maps.regions.range_mut(a..e) {
                r.allocation = a;
                r.watch = flags & MEM_WRITE_WATCH != 0;
            }
            maps.own(a, e);
        }
        for (&s, r) in maps.regions.range_mut(a..e) {
            let access = if commit { host_prot(protection, r.watch) } else { 0 };
            let access = if r.mapped && super::dmabuf::is_view(s) { access & !libc::PROT_EXEC } else { access };
            if unsafe { k_mprotect(s as *mut _, r.end - s, access) } != 0 {
                return failure();
            }
            if commit && r.watch && !kww_committed(s, r.end, protection) {
                return failure();
            }
            r.committed = commit;
            r.protection = protection;
        }
        return a as *mut _;
    }
    let watch = flags & MEM_WRITE_WATCH != 0;
    let access = if commit { host_prot(protection, watch) } else { 0 };
    let p = unsafe {
        k_mmap(
            a as *mut _,
            e - a,
            access,
            libc::MAP_PRIVATE
                | libc::MAP_ANONYMOUS
                | libc::MAP_NORESERVE
                | if a != 0 { libc::MAP_FIXED_NOREPLACE } else { 0 },
            -1,
            0,
        )
    };
    if p == libc::MAP_FAILED {
        return failure();
    }
    if a != 0 && p as usize != a {
        unsafe {
            k_munmap(p, e - a);
        }
        return failure();
    }
    let at = p as usize;
    if commit && watch && !kww_committed(at, at + e - a, protection) {
        unsafe {
            k_munmap(p, e - a);
        }
        return failure();
    }
    maps.own(at, at + e - a);
    maps.regions.insert(
        at,
        Region {
            end: at + e - a,
            allocation: at,
            protection,
            committed: commit,
            mapped: false,
            watch,
        },
    );
    p
}
pub unsafe fn VirtualAlloc2(
    _process: HANDLE,
    address: *const c_void,
    size: usize,
    flags: u32,
    protection: u32,
    _params: *const c_void,
    _count: u32,
) -> *mut c_void {
    unsafe { VirtualAlloc(address, size, flags, protection) }
}
pub unsafe fn VirtualFree(address: *mut c_void, size: usize, flags: u32) -> i32 {
    let a = address as usize;
    let mut maps = MAPS.lock();
    let Some((_, r)) = maps.find(a).map(|(s, r)| (s, r.clone())) else {
        return 0;
    };
    let end = if size == 0 {
        maps.alloc_max_end(r.allocation).unwrap_or(r.end)
    } else {
        let Some((_, e)) = bounds(a, size) else {
            return 0;
        };
        e
    };
    if !maps.owns(a, end) {
        return 0;
    }
    let r_allocation = r.allocation;
    if flags & MEM_PRESERVE_PLACEHOLDER != 0
        && maps
            .regions
            .range(a..end)
            .any(|(_, r)| r.committed || r.watch)
    {
        // Releasing private backing preserves the address reservation, but discards contents
        // and write-watch state. A split of an untouched placeholder needs no syscall.
        if r.mapped {
            return 0;
        }
        let p = unsafe {
            k_mmap(
                address,
                end - a,
                0,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return 0;
        }
        maps.remove(a, end);
        maps.own(a, end);
        maps.regions.insert(
            a,
            Region {
                end,
                allocation: a,
                protection: PAGE_NOACCESS,
                committed: false,
                mapped: false,
                watch: false,
            },
        );
        return 1;
    }
    if flags & MEM_PRESERVE_PLACEHOLDER != 0 || flags & MEM_COALESCE_PLACEHOLDERS != 0 {
        // Splitting/coalescing a placeholder only changes bookkeeping. Already inaccessible.
        maps.split(a);
        maps.split(end);
        if flags & MEM_COALESCE_PLACEHOLDERS != 0 {
            if maps
                .regions
                .range(a..end)
                .any(|(_, r)| r.committed || r.mapped)
            {
                return 0;
            }
            maps.remove(a, end);
            maps.own(a, end);
            maps.regions.insert(
                a,
                Region {
                    end,
                    allocation: a,
                    protection: PAGE_NOACCESS,
                    committed: false,
                    mapped: false,
                    watch: false,
                },
            );
        } else {
            let hi = maps.alloc_end(r_allocation).max(r_allocation + 1);
            let mut owned: Vec<(usize, usize)> = Vec::new();
            for (&s, r) in maps.regions.range_mut(r_allocation..hi) {
                if !r.committed && r.allocation == r_allocation {
                    r.allocation = s;
                    owned.push((s, r.end));
                }
            }
            for (s, e) in owned {
                maps.own(s, e);
            }
        }
        return 1;
    }
    if flags & MEM_DECOMMIT != 0 {
        if unsafe { k_mprotect(address, end - a, 0) } != 0 {
            return 0;
        }
        if unsafe { k_madvise(address, end - a, libc::MADV_DONTNEED) } != 0 {
            return 0;
        }
        maps.split(a);
        maps.split(end);
        for (_, r) in maps.regions.range_mut(a..end) {
            r.committed = false;
            r.protection = PAGE_NOACCESS;
        }
        maps.forget_dirty(a, end);
        return 1;
    }
    if flags & MEM_RELEASE != 0 && unsafe { k_munmap(address, end - a) } == 0 {
        maps.remove(a, end);
        1
    } else {
        0
    }
}
pub unsafe fn VirtualProtect(
    address: *const c_void,
    size: usize,
    protection: u32,
    old: *mut u32,
) -> i32 {
    let Some((a, e)) = bounds(address as usize, size) else {
        return 0;
    };
    let mut maps = MAPS.lock();
    if !maps.owns(a, e) {
        if !old.is_null() {
            unsafe {
                *old = PAGE_READWRITE;
            }
        }
        return (unsafe { k_mprotect(a as *mut _, e - a, prot(protection)) } == 0) as i32;
    }
    if !old.is_null() {
        unsafe {
            *old = maps.find(a).unwrap().1.protection;
        }
    }
    maps.split(a);
    maps.split(e);
    for (&s, r) in maps.regions.range_mut(a..e) {
        let access = host_prot(protection, r.watch);
        let access = if r.mapped && super::dmabuf::is_view(s) { access & !libc::PROT_EXEC } else { access };
        if unsafe { k_mprotect(s as *mut _, r.end - s, access) } != 0 {
            return 0;
        }
        // (Registration only: a protection change keeps the pages' written state.)
        if r.watch && r.committed && prot(protection) != 0 {
            if let Some(k) = super::kww::get() {
                if !k.register(s, r.end - s) {
                    return 0;
                }
            }
        }
        r.protection = protection;
    }
    1
}
pub unsafe fn VirtualQuery(
    address: *const c_void,
    out: *mut MEMORY_BASIC_INFORMATION,
    _size: usize,
) -> usize {
    if out.is_null() {
        return 0;
    }
    let a = address as usize;
    let maps = MAPS.lock();
    if let Some((s, r)) = maps.find(a) {
        let (end, armed) = if r.committed && r.protection == PAGE_READWRITE {
            crate::gpu::resident::linux_protection_span(a as u64, r.end as u64)
        } else { (r.end as u64, false) };
        let start = if r.committed && r.protection == PAGE_READWRITE { a & !(PAGE - 1) } else { s };
        unsafe {
            *out = MEMORY_BASIC_INFORMATION {
                BaseAddress: start as _,
                AllocationBase: r.allocation as _,
                AllocationProtect: r.protection,
                PartitionId: 0,
                RegionSize: end as usize - start,
                State: if r.committed { MEM_COMMIT } else { MEM_RESERVE },
                Protect: if armed { PAGE_READONLY } else { r.protection },
                Type: if r.mapped { MEM_MAPPED } else { MEM_PRIVATE },
            };
        }
        return std::mem::size_of::<MEMORY_BASIC_INFORMATION>();
    }
    drop(maps);
    // Includes Rust stacks/heap and Vulkan driver mappings; queried only outside signal context.
    if let Ok(text) = std::fs::read_to_string("/proc/self/maps") {
        let mut next = usize::MAX;
        for line in text.lines() {
            let mut fields = line.split_whitespace();
            let Some(range) = fields.next() else { continue };
            let Some((lo, hi)) = range.split_once('-') else {
                continue;
            };
            let (Ok(s), Ok(e)) = (usize::from_str_radix(lo, 16), usize::from_str_radix(hi, 16))
            else {
                continue;
            };
            if s > a {
                next = next.min(s);
            }
            if a >= s && a < e {
                let p = fields.next().unwrap_or("---").as_bytes();
                let protection = match (
                    p.first() == Some(&b'r'),
                    p.get(1) == Some(&b'w'),
                    p.get(2) == Some(&b'x'),
                ) {
                    (_, true, true) => PAGE_EXECUTE_READWRITE,
                    (_, true, false) => PAGE_READWRITE,
                    (true, false, true) => PAGE_EXECUTE_READ,
                    (true, false, false) => PAGE_READONLY,
                    (_, _, true) => PAGE_EXECUTE,
                    _ => PAGE_NOACCESS,
                };
                unsafe {
                    *out = MEMORY_BASIC_INFORMATION {
                        BaseAddress: s as _,
                        AllocationBase: s as _,
                        AllocationProtect: protection,
                        PartitionId: 0,
                        RegionSize: e - s,
                        State: MEM_COMMIT,
                        Protect: protection,
                        Type: MEM_PRIVATE,
                    };
                }
                return std::mem::size_of::<MEMORY_BASIC_INFORMATION>();
            }
        }
        if next != usize::MAX {
            let s = a & !(PAGE - 1);
            unsafe {
                *out = MEMORY_BASIC_INFORMATION {
                    BaseAddress: s as _,
                    AllocationBase: std::ptr::null_mut(),
                    AllocationProtect: 0,
                    PartitionId: 0,
                    RegionSize: next - s,
                    State: MEM_FREE,
                    Protect: PAGE_NOACCESS,
                    Type: 0,
                };
            }
            return std::mem::size_of::<MEMORY_BASIC_INFORMATION>();
        }
    }
    0
}
pub unsafe fn CreateFileMappingW(
    _file: HANDLE,
    _attrs: *const c_void,
    _protect: u32,
    hi: u32,
    lo: u32,
    _name: *const u16,
) -> HANDLE {
    let len = ((hi as u64) << 32) | lo as u64;
    // (Driver-owned memory where the GPU must import it cheaply: `super::dmabuf`.)
    if super::dmabuf::wanted_now() {
        if let Some(h) = super::dmabuf::create(len) {
            return h as HANDLE;
        }
    }
    let fd = unsafe { libc::memfd_create(c"regaliant-section".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return failure();
    }
    if unsafe { libc::ftruncate(fd, len as i64) } != 0 {
        unsafe {
            libc::close(fd);
        }
        return failure();
    }
    (fd as usize + 1) as HANDLE
}
pub unsafe fn MapViewOfFile3(
    section: HANDLE,
    _process: HANDLE,
    address: *const c_void,
    off: u64,
    size: usize,
    flags: u32,
    protection: u32,
    _params: *const c_void,
    _count: u32,
) -> MEMORY_MAPPED_VIEW_ADDRESS {
    let mut maps = MAPS.lock();
    let a = address as usize;
    let Some((_, e)) = bounds(a, size) else {
        return MEMORY_MAPPED_VIEW_ADDRESS { Value: failure() };
    };
    let fixed = if a == 0 {
        0
    } else if flags & MEM_REPLACE_PLACEHOLDER != 0 && maps.owns(a, e) {
        libc::MAP_FIXED
    } else {
        libc::MAP_FIXED_NOREPLACE
    };
    let p = if super::dmabuf::is_handle(section as usize) {
        match super::dmabuf::map(section as usize, a, off, size, prot(protection), fixed) {
            Some(p) => p as *mut c_void,
            None => libc::MAP_FAILED,
        }
    } else {
        unsafe {
            k_mmap(
                a as _,
                size,
                prot(protection),
                libc::MAP_SHARED | fixed,
                section as i32 - 1,
                off as i64,
            )
        }
    };
    if p == libc::MAP_FAILED {
        return MEMORY_MAPPED_VIEW_ADDRESS { Value: failure() };
    }
    let s = p as usize;
    maps.remove(s, s + size);
    maps.own(s, s + size);
    maps.regions.insert(
        s,
        Region {
            end: s + size,
            allocation: s,
            protection,
            committed: true,
            mapped: true,
            watch: false,
        },
    );
    MEMORY_MAPPED_VIEW_ADDRESS { Value: p }
}
/// Runs `f` holding the mapping table's lock: no VirtualProtect, view change or write-watch
/// protection meanwhile (`vma_rejoin`; taken after `resident::remap_guard`, as view changes do).
pub(crate) fn with_maps<R>(f: impl FnOnce() -> R) -> R {
    let _maps = MAPS.lock();
    f()
}

/// The mapping table's size: (regions, written pages recorded) (diagnosis).
pub(crate) fn table_sizes() -> (usize, usize) {
    let maps = MAPS.lock();
    (maps.regions.len(), maps.dirty.len())
}
pub unsafe fn UnmapViewOfFile2(
    _process: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    flags: u32,
) -> i32 {
    let mut maps = MAPS.lock();
    let a = view.Value as usize;
    let Some((s, mut r)) = maps.find(a).map(|(s, r)| (s, r.clone())) else {
        return 0;
    };
    if a != s {
        return 0;
    }
    r.end = maps.alloc_max_end(r.allocation).unwrap_or(r.end);
    if flags & MEM_PRESERVE_PLACEHOLDER != 0 {
        let p = unsafe {
            k_mmap(
                view.Value,
                r.end - a,
                0,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return 0;
        }
        super::dmabuf::unmapped(a, r.end);
        maps.remove(a, r.end);
        maps.regions.insert(
            a,
            Region {
                protection: PAGE_NOACCESS,
                committed: false,
                mapped: false,
                ..r
            },
        );
        1
    } else {
        if unsafe { k_munmap(view.Value, r.end - a) } != 0 {
            return 0;
        }
        super::dmabuf::unmapped(a, r.end);
        maps.remove(a, r.end);
        1
    }
}
/// A queued fault may outlive the temporary no-access interval of a section split. Only
/// retry when our owned, committed mapping currently permits the actual access. Unowned
/// addresses, guard pages and genuine protection violations remain fatal.
pub fn mapping_allows(address: usize, write: bool) -> bool {
    let maps = MAPS.lock();
    maps.find(address).is_some_and(|(_, r)| {
        r.committed
            && r.protection & PAGE_GUARD == 0
            && prot(r.protection)
                & if write {
                    libc::PROT_WRITE
                } else {
                    libc::PROT_READ
                }
                != 0
            && !(write && r.watch && super::kww::get().is_none())
    })
}

/// Called by the fault service, never directly from the signal handler.
pub fn write_watch_fault(address: usize) -> bool {
    let page = address & !(PAGE - 1);
    let mut maps = MAPS.lock();
    let Some((_, r)) = maps.find(page) else {
        return false;
    };
    if !r.watch || !r.committed || !writable(r.protection) {
        return false;
    }
    let access = prot(r.protection);
    if unsafe { k_mprotect(page as _, PAGE, access) } != 0 {
        return false;
    }
    super::vma_rejoin::touched(page as u64, PAGE as u64);
    maps.dirty.insert(page);
    true
}
pub unsafe fn GetWriteWatch(
    flags: u32,
    address: *const c_void,
    size: usize,
    pages: *mut *mut c_void,
    count: *mut usize,
    granularity: *mut u32,
) -> u32 {
    if count.is_null() || granularity.is_null() {
        return libc::EINVAL as u32;
    }
    let Some((a, e)) = bounds(address as usize, size) else {
        return libc::EINVAL as u32;
    };
    let mut maps = MAPS.lock();
    let Some((_, r)) = maps.find(a) else {
        return libc::EINVAL as u32;
    };
    if !r.watch || !maps.owns(a, e) {
        return libc::EINVAL as u32;
    }
    if let Some(k) = super::kww::get() {
        return unsafe { kernel_write_watch(k, maps, flags & 1 != 0, a, e, pages, count, granularity) };
    }
    let dirty: Vec<_> = maps.dirty.range(a..e).copied().collect();
    let cap = unsafe { *count };
    unsafe {
        *granularity = PAGE as u32;
        *count = dirty.len();
    }
    if dirty.len() > cap {
        return libc::ENOSPC as u32;
    }
    if pages.is_null() && !dirty.is_empty() {
        return libc::EINVAL as u32;
    }
    for (i, p) in dirty.iter().enumerate() {
        unsafe {
            *pages.add(i) = *p as _;
        }
    }
    if flags & 1 != 0 {
        maps.split(a);
        maps.split(e);
        for (&s, r) in maps.regions.range(a..e) {
            if r.committed
                && unsafe {
                    k_mprotect(s as _, r.end - s, prot(r.protection) & !libc::PROT_WRITE)
                } != 0
            {
                return unsafe { GetLastError() };
            }
            super::vma_rejoin::touched(s as u64, (r.end - s) as u64);
        }
        maps.forget_dirty(a, e);
    }
    0
}
/// `GetWriteWatch` over the kernel write watch (`kww`): the written pages of the committed
/// watched regions in [a, e), plus any recorded by the mprotect path (`maps.dirty`). With
/// `reset` the scan re-protects them; pages that do not fit the caller's array stay recorded
/// in `maps.dirty`, so none is lost to ERROR_NOT_ENOUGH_MEMORY. The scans run without the
/// mapping table's lock (each takes microseconds, but other threads' takes and every
/// VirtualAlloc/VirtualProtect queued behind it: ~4 ms takes on an RX 9060 XT); a part whose
/// mapping changed meanwhile, so that its scan fails, counts as written throughout.
unsafe fn kernel_write_watch(
    k: &super::kww::Kww,
    maps: parking_lot::MutexGuard<'_, Maps>,
    reset: bool,
    a: usize,
    e: usize,
    pages: *mut *mut c_void,
    count: *mut usize,
    granularity: *mut u32,
) -> u32 {
    let parts: Vec<(usize, usize)> = maps
        .regions
        .range(..e)
        .rev()
        .take_while(|(_, r)| r.end > a)
        .filter(|(_, r)| r.watch && r.committed && prot(r.protection) != 0)
        .map(|(&s, r)| (s.max(a), r.end.min(e)))
        .collect();
    let mut dirty: Vec<usize> = maps.dirty.range(a..e).copied().collect();
    drop(maps);
    for (s, t) in parts {
        let mark = dirty.len();
        if !k.scan(s, t, reset, &mut dirty) {
            dirty.truncate(mark);
            dirty.extend((s..t).step_by(PAGE));
        }
    }
    let mut maps = MAPS.lock();
    dirty.sort_unstable();
    dirty.dedup();
    let cap = unsafe { *count };
    unsafe {
        *granularity = PAGE as u32;
        *count = dirty.len();
    }
    if dirty.len() > cap || (pages.is_null() && !dirty.is_empty()) {
        // (A reset scan already re-protected them: keep them for the next query.)
        maps.dirty.extend(dirty.iter().copied());
        return if dirty.len() > cap { libc::ENOSPC as u32 } else { libc::EINVAL as u32 };
    }
    for (i, p) in dirty.iter().enumerate() {
        unsafe {
            *pages.add(i) = *p as _;
        }
    }
    // (A non-reset query leaves the kernel's bits set, so it loses nothing it reported; a reset
    // forgets only what it reported, not pages recorded while the scans ran unlocked.)
    if reset {
        for p in &dirty {
            maps.dirty.remove(p);
        }
    }
    0
}
pub unsafe fn CloseHandle(h: HANDLE) -> i32 {
    if super::dmabuf::is_handle(h as usize) {
        super::dmabuf::close(h as usize);
        return 1;
    }
    if h as isize > 0 {
        (unsafe { libc::close(h as i32 - 1) } == 0) as i32
    } else {
        1
    }
}
pub unsafe fn GetCurrentProcess() -> HANDLE {
    INVALID_HANDLE_VALUE
}
pub unsafe fn GetCurrentProcessId() -> u32 {
    std::process::id()
}
pub unsafe fn GetCurrentThreadId() -> u32 {
    unsafe { libc::syscall(libc::SYS_gettid) as u32 }
}
pub unsafe fn GetCurrentThread() -> HANDLE {
    unsafe { (-(GetCurrentThreadId() as isize) - 2) as HANDLE }
}
pub unsafe fn GetCurrentProcessorNumber() -> u32 {
    unsafe { libc::sched_getcpu().max(0) as u32 }
}
pub unsafe fn QueryPerformanceCounter(out: *mut i64) -> i32 {
    let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0 {
        return 0;
    }
    unsafe {
        *out = ts.tv_sec * 1_000_000_000 + ts.tv_nsec;
    }
    1
}
pub unsafe fn QueryPerformanceFrequency(out: *mut i64) -> i32 {
    unsafe {
        *out = 1_000_000_000;
    }
    1
}
pub const INFINITE: u32 = u32::MAX;
pub unsafe fn WaitOnAddress(
    address: *const c_void,
    compare: *const c_void,
    size: usize,
    ms: u32,
) -> i32 {
    static RETURN_ON_WAKE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let return_on_wake = *RETURN_ON_WAKE.get_or_init(|| std::env::var("DS_LINUX_ADDRESS_WAKE").ok().as_deref() != Some("0"));
    unsafe { wait_on_address(address, compare, size, ms, return_on_wake) }
}

/// Threads in `wait_on_address` by address (8-byte words share a bucket: a label's waker wakes
/// both halves): `WakeByAddressAll` makes its futex call only when one may wait there. The
/// graphics CP wakes at every label it writes and every promise it submits, and those calls, with
/// no one waiting as a rule, were ~0.7% of its samples (P78, 2026-12-02). (The waiter counts
/// itself before it compares; the waker fences after its change before it reads the count: a
/// waker that finds none ran before the count, and the waiter's compare then sees the change. A
/// wake that changes no word, a promise, is lost before the waiter's futex call either way.)
static WAITERS: [std::sync::atomic::AtomicU32; 64] = [const { std::sync::atomic::AtomicU32::new(0) }; 64];

#[inline]
fn waiters(address: *const c_void) -> &'static std::sync::atomic::AtomicU32 {
    &WAITERS[((address as usize >> 3).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 58) & 63]
}

struct Waiting(&'static std::sync::atomic::AtomicU32);

impl Drop for Waiting {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

unsafe fn wait_on_address(address: *const c_void, compare: *const c_void, size: usize, ms: u32, return_on_wake: bool) -> i32 {
    if !matches!(size, 1 | 2 | 4 | 8) {
        return 0;
    }
    let counted = waiters(address);
    counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let _waiting = Waiting(counted);
    let deadline = std::time::Instant::now()
        + std::time::Duration::from_millis(if ms == INFINITE { 86_400_000 } else { ms } as u64);
    loop {
        if unsafe { libc::memcmp(address, compare, size) } != 0 {
            return 1;
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return 0;
        }
        // Futex operates on the low 32 bits; a wake accompanies changes to either half.
        let timeout = (deadline - now).min(std::time::Duration::from_millis(10));
        let ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: timeout.as_nanos() as _,
        };
        if size >= 4 && address as usize % 4 == 0 {
            // Compare against the caller's snapshot, not a newly loaded word that could
            // have changed since memcmp. EAGAIN is a valid early wake too.
            let seen = unsafe { if return_on_wake { std::ptr::read_unaligned(compare as *const u32) } else { std::ptr::read_volatile(address as *const u32) } };
            let result = unsafe {
                libc::syscall(
                    libc::SYS_futex,
                    address,
                    libc::FUTEX_WAIT | libc::FUTEX_PRIVATE_FLAG,
                    seen,
                    &ts,
                )
            };
            // A wake can publish a GPU label promise without writing the guest word.
            // The caller rechecks both conditions. Hiding that wake here forced a full
            // 1ms timeout per cross-queue wait. Do not weaken any renderer dependency.
            if return_on_wake && (result == 0 || unsafe { *libc::__errno_location() } == libc::EAGAIN) {
                return 1;
            }
        } else {
            std::thread::sleep(timeout);
        }
    }
}
pub unsafe fn WakeByAddressAll(address: *const c_void) {
    std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
    if waiters(address).load(std::sync::atomic::Ordering::SeqCst) == 0 {
        return;
    }
    unsafe {
        libc::syscall(
            libc::SYS_futex,
            address,
            libc::FUTEX_WAKE | libc::FUTEX_PRIVATE_FLAG,
            i32::MAX,
        );
    }
}
pub const THREAD_PRIORITY_NORMAL: i32 = 0;
pub const THREAD_PRIORITY_BELOW_NORMAL: i32 = -1;
pub const THREAD_PRIORITY_LOWEST: i32 = -2;
pub const THREAD_PRIORITY_ABOVE_NORMAL: i32 = 1;
pub const THREAD_PRIORITY_HIGHEST: i32 = 2;
pub const THREAD_QUERY_LIMITED_INFORMATION: u32 = 0;
pub const THREAD_SET_LIMITED_INFORMATION: u32 = 0;
pub const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0;
pub unsafe fn SetThreadPriority(_h: HANDLE, _priority: i32) -> i32 {
    unsafe {
        *libc::__errno_location() = libc::ENOTSUP;
    }
    0
} // No silent realtime elevation.
pub unsafe fn OpenThread(_access: u32, _inherit: i32, id: u32) -> HANDLE {
    (-(id as isize) - 2) as HANDLE
}
pub unsafe fn OpenProcess(_access: u32, _inherit: i32, id: u32) -> HANDLE {
    (-(id as isize) - 2) as HANDLE
}
pub unsafe fn GetExitCodeProcess(h: HANDLE, out: *mut u32) -> i32 {
    unsafe {
        *out = if libc::kill((-(h as isize) - 2) as i32, 0) == 0 {
            259
        } else {
            0
        };
    }
    1
}
pub unsafe fn ReadProcessMemory(
    _h: HANDLE,
    base: *const c_void,
    to: *mut c_void,
    size: usize,
    read: *mut usize,
) -> i32 {
    let local = libc::iovec {
        iov_base: to,
        iov_len: size,
    };
    let remote = libc::iovec {
        iov_base: base as _,
        iov_len: size,
    };
    let mut n = unsafe { libc::process_vm_readv(libc::getpid(), &local, 1, &remote, 1, 0) }.max(0) as usize;
    // Driver-owned guest memory (`dmabuf`) is a PFN mapping, which process_vm_readv cannot
    // read: copied directly while it is committed and readable (a text hook's strings had read
    // as empty, and the self-play never saw the title start).
    if n < size {
        let ok = direct_readable(base as usize + n, base as usize + size);
        if ok > 0 {
            unsafe { std::ptr::copy_nonoverlapping((base as *const u8).add(n), (to as *mut u8).add(n), ok) };
            n += ok;
        }
    }
    if !read.is_null() {
        unsafe {
            *read = n;
        }
    }
    (n == size) as i32
}

/// How many bytes from `a` (up to `e`) lie in readable, committed views of driver-owned
/// memory (`dmabuf`), which a plain load reads.
fn direct_readable(a: usize, e: usize) -> usize {
    let maps = MAPS.lock();
    let mut p = a;
    while p < e {
        let Some((_, r)) = maps.find(p) else { break };
        if !(r.mapped && r.committed && prot(r.protection) & libc::PROT_READ != 0 && r.protection & PAGE_GUARD == 0 && super::dmabuf::is_view(p)) {
            break;
        }
        p = r.end.min(e);
    }
    p - a
}
pub unsafe fn GetEnvironmentVariableW(name: *const u16, out: *mut u16, size: u32) -> u32 {
    let mut n = 0;
    while unsafe { *name.add(n) } != 0 {
        n += 1;
    }
    let name = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(name, n) });
    let Ok(value) = std::env::var(name) else {
        return 0;
    };
    let w: Vec<_> = value.encode_utf16().chain(Some(0)).collect();
    if w.len() > size as usize {
        return w.len() as u32;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(w.as_ptr(), out, w.len());
    }
    (w.len() - 1) as u32
}
#[repr(C)]
#[derive(Default)]
pub struct MEMORYSTATUSEX {
    pub dwLength: u32,
    pub dwMemoryLoad: u32,
    pub ullTotalPhys: u64,
    pub ullAvailPhys: u64,
    pub ullTotalPageFile: u64,
    pub ullAvailPageFile: u64,
    pub ullTotalVirtual: u64,
    pub ullAvailVirtual: u64,
    pub ullAvailExtendedVirtual: u64,
}
pub unsafe fn GlobalMemoryStatusEx(out: *mut MEMORYSTATUSEX) -> i32 {
    let mut info: libc::sysinfo = unsafe { std::mem::zeroed() };
    if unsafe { libc::sysinfo(&mut info) } != 0 {
        return 0;
    }
    let u = info.mem_unit as u64;
    unsafe {
        (*out).ullTotalPhys = info.totalram * u;
        (*out).ullAvailPhys = info.freeram * u;
        (*out).ullTotalPageFile = (info.totalram + info.totalswap) * u;
        (*out).ullAvailPageFile = (info.freeram + info.freeswap) * u;
    }
    1
}
#[repr(C)]
#[derive(Default)]
pub struct PROCESS_MEMORY_COUNTERS {
    pub cb: u32,
    pub PageFaultCount: u32,
    pub PeakWorkingSetSize: usize,
    pub WorkingSetSize: usize,
    pub QuotaPeakPagedPoolUsage: usize,
    pub QuotaPagedPoolUsage: usize,
    pub QuotaPeakNonPagedPoolUsage: usize,
    pub QuotaNonPagedPoolUsage: usize,
    pub PagefileUsage: usize,
    pub PeakPagefileUsage: usize,
}
#[repr(C)]
pub struct PROCESS_MEMORY_COUNTERS_EX {
    pub base: PROCESS_MEMORY_COUNTERS,
    pub PrivateUsage: usize,
}
/// No mapped-file names here (Windows' reservation diagnostics only): 0 characters.
pub unsafe fn K32GetMappedFileNameW(_h: HANDLE, _addr: *const core::ffi::c_void, _name: *mut u16, _size: u32) -> u32 {
    0
}
pub unsafe fn GetProcessMemoryInfo(
    _h: HANDLE,
    out: *mut PROCESS_MEMORY_COUNTERS,
    _size: u32,
) -> i32 {
    let mut u: libc::rusage = unsafe { std::mem::zeroed() };
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut u) } != 0 {
        return 0;
    }
    unsafe {
        (*out).PageFaultCount = (u.ru_minflt + u.ru_majflt) as u32;
        (*out).PeakWorkingSetSize = u.ru_maxrss as usize * 1024;
    }
    if let Ok(s) = std::fs::read_to_string("/proc/self/statm") {
        let v: Vec<usize> = s
            .split_whitespace()
            .filter_map(|v| v.parse().ok())
            .collect();
        if v.len() > 1 {
            unsafe {
                (*out).WorkingSetSize = v[1] * PAGE;
                (*out).PagefileUsage = v[0] * PAGE;
            }
        }
    }
    1
}
// --- Calls the native renderer (upstream 0.2.0) makes for Windows-only diagnostics: working-set
// queries and caps, the working-set fault watch, module names. Each reports failure, as Windows
// does when it refuses, and the callers then skip their diagnosis.
pub type HMODULE = *mut c_void;
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct FILETIME {
    pub dwLowDateTime: u32,
    pub dwHighDateTime: u32,
}
pub const STILL_ACTIVE: i32 = 259;
pub const THREAD_QUERY_INFORMATION: u32 = 0x40;
pub const THREAD_SET_INFORMATION: u32 = 0x20;
pub const QUOTA_LIMITS_HARDWS_MIN_DISABLE: u32 = 2;
pub const QUOTA_LIMITS_HARDWS_MAX_ENABLE: u32 = 4;
pub const GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT: u32 = 2;
pub const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: u32 = 4;
/// Ends this process at once with `code` (the process is the only one these callers end).
pub unsafe fn TerminateProcess(_h: HANDLE, code: u32) -> i32 {
    unsafe { libc::_exit(code as i32) }
}
pub unsafe fn GetProcessTimes(_h: HANDLE, _c: *mut FILETIME, _e: *mut FILETIME, _k: *mut FILETIME, _u: *mut FILETIME) -> i32 {
    0
}
pub unsafe fn SetProcessWorkingSetSizeEx(_h: HANDLE, _min: usize, _max: usize, _flags: u32) -> i32 {
    0
}
pub unsafe fn K32QueryWorkingSet(_h: HANDLE, _buf: *mut c_void, _len: u32) -> i32 {
    0
}
pub unsafe fn K32EmptyWorkingSet(_h: HANDLE) -> i32 {
    0
}
#[repr(C)]
#[derive(Clone, Copy)]
pub union PSAPI_WORKING_SET_EX_BLOCK {
    pub Flags: usize,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PSAPI_WORKING_SET_EX_INFORMATION {
    pub VirtualAddress: *mut c_void,
    pub VirtualAttributes: PSAPI_WORKING_SET_EX_BLOCK,
}
pub unsafe fn QueryWorkingSetEx(_h: HANDLE, _buf: *mut c_void, _len: u32) -> i32 {
    0
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PSAPI_WS_WATCH_INFORMATION {
    pub FaultingPc: *mut c_void,
    pub FaultingVa: *mut c_void,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PSAPI_WS_WATCH_INFORMATION_EX {
    pub BasicInfo: PSAPI_WS_WATCH_INFORMATION,
    pub FaultingThreadId: usize,
    pub Flags: usize,
}
pub unsafe fn K32InitializeProcessForWsWatch(_h: HANDLE) -> i32 {
    0
}
pub unsafe fn K32GetWsChangesEx(_h: HANDLE, _buf: *mut PSAPI_WS_WATCH_INFORMATION_EX, _len: *mut u32) -> i32 {
    0
}
/// The whole process's CPU time as cycles at the timestamp counter's rate (Windows counts
/// cycles; `threadcpu` divides by `tsc_hz` again).
pub unsafe fn QueryProcessCycleTime(_h: HANDLE, cycles: *mut u64) -> i32 {
    let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
    if unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut ts) } != 0 {
        return 0;
    }
    let ns = ts.tv_sec as u128 * 1_000_000_000 + ts.tv_nsec as u128;
    unsafe { *cycles = (ns as f64 * crate::gpu::threadcpu::tsc_hz() / 1e9) as u64 };
    1
}
pub unsafe fn GetSystemDirectoryW(_buf: *mut u16, _len: u32) -> u32 {
    0
}
pub unsafe fn GetModuleHandleExW(_flags: u32, _name: *const u16, _out: *mut HMODULE) -> i32 {
    0
}
pub unsafe fn GetModuleFileNameW(_h: HMODULE, _buf: *mut u16, _len: u32) -> u32 {
    0
}

pub mod Win32 {
    pub mod Foundation {
        pub use super::super::{CloseHandle, GetLastError, FILETIME, HANDLE, HMODULE, INVALID_HANDLE_VALUE, STILL_ACTIVE};
    }
    pub mod Storage {
        pub mod FileSystem {
            pub use super::super::super::GetDiskFreeSpaceExW;
        }
    }
    pub mod System {
        pub mod Memory {
            pub use super::super::super::*;
        }
        pub mod Threading {
            pub use super::super::super::*;
        }
        pub mod Performance {
            pub use super::super::super::{QueryPerformanceCounter, QueryPerformanceFrequency};
        }
        pub mod Environment {
            pub use super::super::super::GetEnvironmentVariableW;
        }
        pub mod SystemInformation {
            pub use super::super::super::{
                GetLogicalProcessorInformationEx, GetSystemDirectoryW, GlobalMemoryStatusEx, MEMORYSTATUSEX,
                RelationCache, RelationProcessorCore,
            };
        }
        pub mod ProcessStatus {
            pub use super::super::super::{
                GetProcessMemoryInfo, K32EmptyWorkingSet, K32GetMappedFileNameW, K32GetWsChangesEx, K32InitializeProcessForWsWatch,
                K32QueryWorkingSet, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX, PSAPI_WORKING_SET_EX_INFORMATION,
                PSAPI_WS_WATCH_INFORMATION_EX, QueryWorkingSetEx,
            };
        }
        pub mod LibraryLoader {
            pub use super::super::super::{GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW, GetModuleHandleExW};
        }
        pub mod WindowsProgramming {
            pub use super::super::super::{QueryProcessCycleTime, QueryThreadCycleTime};
        }
        pub mod Diagnostics {
            pub mod Debug {
                pub use super::super::super::super::{
                    CONTEXT, GetThreadContext, ReadProcessMemory, RtlCaptureStackBackTrace,
                };
            }
            pub mod ToolHelp {
                pub use super::super::super::super::{
                    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First,
                    Thread32Next,
                };
            }
        }
    }
}

pub trait OsStrExt {
    fn encode_wide(&self) -> std::vec::IntoIter<u16>;
}
impl OsStrExt for std::ffi::OsStr {
    fn encode_wide(&self) -> std::vec::IntoIter<u16> {
        self.to_string_lossy()
            .encode_utf16()
            .collect::<Vec<_>>()
            .into_iter()
    }
}
pub unsafe fn GetDiskFreeSpaceExW(
    path: *const u16,
    free: *mut u64,
    total: *mut u64,
    available: *mut u64,
) -> i32 {
    let mut n = 0;
    while unsafe { *path.add(n) } != 0 {
        n += 1;
    }
    let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(path, n) });
    let Ok(p) = std::ffi::CString::new(s) else {
        return 0;
    };
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(p.as_ptr(), &mut st) } != 0 {
        return 0;
    }
    unsafe {
        if !free.is_null() {
            *free = st.f_bavail * st.f_frsize;
        }
        if !total.is_null() {
            *total = st.f_blocks * st.f_frsize;
        }
        if !available.is_null() {
            *available = st.f_bfree * st.f_frsize;
        }
    }
    1
}
/// The logical CPUs the process was started on (the main thread's mask, read
/// once; `linux_main` reads it before any thread is pinned). Linux affinity is
/// per thread, so `sched_getaffinity(0)` on a thread pinned by `tune cp_cpus` or
/// `DS_GFX_CPUS` would report that thread's CPUs as the process's: worker counts
/// sized from it halved (8 chunk workers became 4 with the front end on 8 CPUs),
/// and "back to the process's mask" kept the pin. 0 when unreadable.
pub fn launch_cpu_mask() -> usize {
    static MASK: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *MASK.get_or_init(|| {
        let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        if unsafe { libc::sched_getaffinity(libc::getpid(), std::mem::size_of_val(&set), &mut set) } != 0 {
            return 0;
        }
        (0..64).filter(|&cpu| unsafe { libc::CPU_ISSET(cpu, &set) }).fold(0usize, |mask, cpu| mask | (1usize << cpu))
    })
}
pub unsafe fn GetProcessAffinityMask(_h: HANDLE, process: *mut usize, system: *mut usize) -> i32 {
    let mask = launch_cpu_mask();
    if mask == 0 {
        return 0;
    }
    unsafe {
        *process = mask;
        *system = mask;
    }
    1
}
pub unsafe fn SetThreadAffinityMask(h: HANDLE, mask: usize) -> usize {
    let allowed = launch_cpu_mask();
    let mask = mask & allowed;
    if mask == 0 { return 0; }

    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    for cpu in 0..64 {
        if mask & (1 << cpu) != 0 {
            unsafe {
                libc::CPU_SET(cpu, &mut set);
            }
        }
    }
    if unsafe {
        libc::sched_setaffinity(
            (-(h as isize) - 2) as i32,
            std::mem::size_of_val(&set),
            &set,
        )
    } == 0
    {
        mask
    } else {
        0
    }
}
pub unsafe fn QueryThreadCycleTime(_h: HANDLE, _cycles: *mut u64) -> i32 {
    0
}
pub const RelationProcessorCore: i32 = 0;
pub const RelationCache: i32 = 2;
/// The physical cores (RelationProcessorCore) or the caches (RelationCache) of logical CPUs 0-63
/// from sysfs, as Windows' SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX records (processor group 0) for
/// `gpu::prio`'s core and cache placement. Until 2026-12-05 this returned nothing on Linux, so
/// placements by core (`prio::own_core`) never happened here. A core's EfficiencyClass is 1 for
/// the CPUs of a hybrid Intel processor's performance cores (`/sys/devices/cpu_core/cpus`), 0
/// otherwise (as Windows reports a processor of one kind).
pub unsafe fn GetLogicalProcessorInformationEx(relation: i32, buffer: *mut c_void, len: *mut u32) -> i32 {
    let records = processor_records(relation);
    let need = records.len() as u32;
    if buffer.is_null() || len.is_null() || unsafe { *len } < need {
        if !len.is_null() {
            unsafe { *len = need };
        }
        return 0;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(records.as_ptr(), buffer as *mut u8, records.len());
        *len = need;
    }
    (need > 0) as i32
}

/// `GetLogicalProcessorInformationEx`'s records for `relation`, built from sysfs.
fn processor_records(relation: i32) -> Vec<u8> {
    let cpu_dir = |cpu: usize| format!("/sys/devices/system/cpu/cpu{cpu}");
    let read = |p: String| std::fs::read_to_string(p).ok().map(|s| s.trim().to_string());
    let cpus: Vec<usize> = (0..64).filter(|&c| std::path::Path::new(&cpu_dir(c)).exists()).collect();
    // Sorted distinct masks of the CPUs sharing a core (or a cache), each once.
    let mut groups: Vec<(u64, [u8; 2])> = Vec::new();
    let mut add = |mask: u64, tag: [u8; 2]| {
        if mask != 0 && !groups.iter().any(|g| g.0 == mask && g.1 == tag) {
            groups.push((mask, tag));
        }
    };
    if relation == RelationProcessorCore {
        let performance = read("/sys/devices/cpu_core/cpus".into()).map(|s| cpu_list_mask(&s));
        for &c in &cpus {
            let mask = read(format!("{}/topology/thread_siblings_list", cpu_dir(c))).map_or(1u64 << c, |s| cpu_list_mask(&s));
            let class = performance.is_some_and(|p| p & mask != 0) as u8;
            add(mask, [class, 0]);
        }
    } else if relation == RelationCache {
        for &c in &cpus {
            for i in 0..8 {
                let dir = format!("{}/cache/index{i}", cpu_dir(c));
                let Some(level) = read(format!("{dir}/level")).and_then(|s| s.parse::<u8>().ok()) else { break };
                let kind = match read(format!("{dir}/type")).as_deref() {
                    Some("Instruction") => 1u8,
                    Some("Data") => 2,
                    _ => 0, // CacheUnified
                };
                if let Some(mask) = read(format!("{dir}/shared_cpu_list")).map(|s| cpu_list_mask(&s)) {
                    add(mask, [level, kind]);
                }
            }
        }
    } else {
        return Vec::new();
    }
    groups.sort_by_key(|g| (g.0.trailing_zeros(), g.1));
    let mut out = Vec::new();
    for (mask, tag) in groups {
        if relation == RelationProcessorCore {
            // Relationship, Size, PROCESSOR_RELATIONSHIP { Flags (LTP_PC_SMT), EfficiencyClass,
            // Reserved[20], GroupCount 1, GroupMask[0] { Mask, Group 0, Reserved[3] } }.
            let mut r = [0u8; 48];
            r[0..4].copy_from_slice(&(RelationProcessorCore as u32).to_le_bytes());
            r[4..8].copy_from_slice(&48u32.to_le_bytes());
            r[8] = (mask.count_ones() > 1) as u8;
            r[9] = tag[0];
            r[30..32].copy_from_slice(&1u16.to_le_bytes());
            r[32..40].copy_from_slice(&mask.to_le_bytes());
            out.extend_from_slice(&r);
        } else {
            // Relationship, Size, CACHE_RELATIONSHIP { Level, Associativity, LineSize, CacheSize,
            // Type, Reserved[18], GroupCount 1, GroupMask { Mask, Group 0, Reserved[3] } }.
            let mut r = [0u8; 56];
            r[0..4].copy_from_slice(&(RelationCache as u32).to_le_bytes());
            r[4..8].copy_from_slice(&56u32.to_le_bytes());
            r[8] = tag[0];
            r[16..20].copy_from_slice(&(tag[1] as u32).to_le_bytes());
            r[38..40].copy_from_slice(&1u16.to_le_bytes());
            r[40..48].copy_from_slice(&mask.to_le_bytes());
            out.extend_from_slice(&r);
        }
    }
    out
}

/// A sysfs CPU list ("0-3,8,10-11") as a mask of CPUs 0-63.
fn cpu_list_mask(s: &str) -> u64 {
    let mut m = 0u64;
    for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (a, b) = part.split_once('-').unwrap_or((part, part));
        if let (Ok(a), Ok(b)) = (a.trim().parse::<u32>(), b.trim().parse::<u32>()) {
            for c in a..=b.min(63) {
                m |= 1u64 << c;
            }
        }
    }
    m
}
pub const THREAD_GET_CONTEXT: u32 = 0;
pub const THREAD_SUSPEND_RESUME: u32 = 0;
pub const TH32CS_SNAPTHREAD: u32 = 4;
#[repr(C)]
pub struct THREADENTRY32 {
    pub dwSize: u32,
    pub cntUsage: u32,
    pub th32ThreadID: u32,
    pub th32OwnerProcessID: u32,
    pub tpBasePri: i32,
    pub tpDeltaPri: i32,
    pub dwFlags: u32,
}
pub unsafe fn CreateToolhelp32Snapshot(_flags: u32, _pid: u32) -> HANDLE {
    INVALID_HANDLE_VALUE
}
pub unsafe fn Thread32First(_h: HANDLE, _entry: *mut THREADENTRY32) -> i32 {
    0
}
pub unsafe fn Thread32Next(_h: HANDLE, _entry: *mut THREADENTRY32) -> i32 {
    0
}
pub unsafe fn SuspendThread(_h: HANDLE) -> u32 {
    u32::MAX
}
impl std::ops::Deref for PROCESS_MEMORY_COUNTERS_EX {
    type Target = PROCESS_MEMORY_COUNTERS;
    fn deref(&self) -> &Self::Target {
        &self.base
    }
}
impl std::ops::DerefMut for PROCESS_MEMORY_COUNTERS_EX {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.base
    }
}

#[repr(C)]
pub struct CONTEXT {
    pub ContextFlags: u32,
}
pub unsafe fn GetThreadContext(_h: HANDLE, _ctx: *mut CONTEXT) -> i32 {
    0
}
pub unsafe fn ResumeThread(_h: HANDLE) -> u32 {
    u32::MAX
}
pub unsafe fn RtlCaptureStackBackTrace(
    skip: u32,
    count: u32,
    out: *mut *mut c_void,
    _hash: *mut u32,
) -> u16 {
    unsafe extern "C" {
        fn backtrace(buffer: *mut *mut c_void, size: i32) -> i32;
    }
    let mut frames = [std::ptr::null_mut(); 128];
    let n = unsafe { backtrace(frames.as_mut_ptr(), 128) }.max(0) as usize;
    let skip = (skip as usize).min(n);
    let take = (count as usize).min(n - skip);
    unsafe {
        std::ptr::copy_nonoverlapping(frames.as_ptr().add(skip), out, take);
    }
    take as u16
}

/// Host I/O cannot take a userspace write fault: explicitly dirty/unprotect watched buffers.
pub fn prepare_kernel_write(base: u64, len: u64) {
    let Some(end) = base.checked_add(len) else {
        return;
    };
    let mut page = base as usize & !(PAGE - 1);
    while page < (end as usize) {
        write_watch_fault(page);
        page += PAGE;
    }
}

#[cfg(test)]
mod tests {
    // Use a kernel-confirmed wake, not a scheduler-sensitive sleep before waking.
    fn wake_unchanged_word(return_on_wake: bool) -> i32 {
        use std::sync::{Arc, atomic::AtomicU64};
        let word = Arc::new(AtomicU64::new(7));
        let other = word.clone();
        let waiter = std::thread::spawn(move || {
            let expected = 7u64;
            unsafe { super::wait_on_address(other.as_ptr() as _, &expected as *const _ as _, 8, 250, return_on_wake) }
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let woken = unsafe { libc::syscall(libc::SYS_futex, word.as_ptr(), libc::FUTEX_WAKE | libc::FUTEX_PRIVATE_FLAG, i32::MAX) };
            if woken > 0 { break; }
            assert!(!waiter.is_finished() && std::time::Instant::now() < deadline, "waiter never slept");
            std::thread::yield_now();
        }
        waiter.join().unwrap()
    }

    #[test]
    fn address_wake_returns_to_check_external_predicate() {
        // The old shim consumes the wake and eventually times out with unchanged memory.
        assert_eq!(wake_unchanged_word(false), 0);
        assert_eq!(wake_unchanged_word(true), 1);
    }

    #[test]
    fn address_wait_preserves_changed_value_and_timeout() {
        let word = 7u64;
        let changed = 6u64;
        unsafe {
            assert_eq!(super::wait_on_address(&word as *const _ as _, &changed as *const _ as _, 8, 0, true), 1);
            assert_eq!(super::wait_on_address(&word as *const _ as _, &word as *const _ as _, 8, 0, true), 0);
            assert_eq!(super::wait_on_address(&word as *const _ as _, &word as *const _ as _, 3, 0, true), 0);
        }
    }

    use super::*;

    #[test]
    fn positional_file_read_completes_after_short_copy_and_efault() {
        use std::os::fd::{FromRawFd, AsRawFd};
        use std::os::unix::fs::FileExt;
        crate::hle::kernel::time::init();
        unsafe {
            let fd = libc::memfd_create(c"regaliant-mixed-read-test".as_ptr(), libc::MFD_CLOEXEC);
            assert!(fd >= 0);
            let file = std::fs::File::from_raw_fd(fd);
            let bytes: Vec<u8> = (0..6 * PAGE + 73).map(|i| (i.wrapping_mul(37) ^ (i >> 9)) as u8).collect();
            assert_eq!(file.write_at(&bytes, 0).unwrap(), bytes.len());
            let p = VirtualAlloc(std::ptr::null(), 8 * PAGE, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE);
            assert!(!p.is_null());
            let _stack = crate::platform::signals::SignalStack::new().unwrap();
            std::ptr::write_bytes(p, 0xcc, 8 * PAGE);
            let reset = || {
                let mut pages = [std::ptr::null_mut(); 8];
                let mut n = pages.len();
                let mut granularity = 0;
                assert_eq!(GetWriteWatch(1, p, 8 * PAGE, pages.as_mut_ptr(), &mut n, &mut granularity), 0);
            };
            reset();
            // Mixed pages before entry, then force a re-arm between preparation and the
            // actual syscall. Linux returns a real short count first, then real EFAULT.
            assert!(write_watch_fault(p as usize));
            assert!(write_watch_fault(p as usize + 2 * PAGE));
            let out = std::slice::from_raw_parts_mut((p as *mut u8).add(17), bytes.len());
            let _write = crate::platform::file_hooks::host_write(out.as_ptr() as u64, out.len() as u64);
            let mut calls = 0;
            let mut saw_short = false;
            let mut saw_fault = false;
            let n = crate::mem::kernel_read_at(&|_| "mixed-protection file test".into(), out, 0, |buf, offset| {
                calls += 1;
                if calls <= 2 {
                    reset();
                    if calls == 1 { assert!(write_watch_fault(p as usize)); }
                }
                let r = file.read_at(buf, offset);
                if calls == 1 { saw_short = r.as_ref().is_ok_and(|&n| n > 0 && n < buf.len()); }
                if calls == 2 { saw_fault = r.as_ref().is_err_and(|e| e.raw_os_error() == Some(libc::EFAULT)); }
                r
            }).unwrap();
            assert!(saw_short && saw_fault && calls >= 3);
            assert_eq!(n, bytes.len());
            assert_eq!(out, bytes, "every byte, including offsets after partial copies");
            assert!(std::slice::from_raw_parts(p.cast::<u8>(), 17).iter().all(|&b| b == 0xcc));
            assert!(std::slice::from_raw_parts((p as *const u8).add(17 + n), 8 * PAGE - 17 - n).iter().all(|&b| b == 0xcc));
            assert!(file.as_raw_fd() >= 0);
            drop(_write);
            assert_eq!(VirtualFree(p, 0, MEM_RELEASE), 1);
        }
    }

    #[test]
    fn partial_decommit_zeros_only_recommitted_private_pages() {
        unsafe {
            let p = VirtualAlloc(std::ptr::null(), 3 * PAGE, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
            assert!(!p.is_null());
            std::ptr::write_bytes(p, 0xff, 3 * PAGE);
            assert_eq!(VirtualAlloc(p, 3 * PAGE, MEM_COMMIT, PAGE_READWRITE), p);
            assert_eq!(*(p as *const u64), u64::MAX, "commit of committed memory preserves it");
            let middle = (p as *mut u8).add(PAGE);
            assert_eq!(VirtualFree(middle.cast(), PAGE, MEM_DECOMMIT), 1);
            assert_eq!(VirtualAlloc(middle.cast(), PAGE, MEM_COMMIT, PAGE_READWRITE), middle.cast());
            assert!(std::slice::from_raw_parts(middle, PAGE).iter().all(|&x| x == 0));
            assert_eq!(*(p as *const u64), u64::MAX);
            assert_eq!(*(middle.add(PAGE) as *const u64), u64::MAX);
            assert_eq!(VirtualFree(p, 0, MEM_RELEASE), 1);
        }
    }

    #[test]
    fn write_watch_recovers_and_kernel_io_marks_dirty() {
        unsafe {
            let p = VirtualAlloc(
                std::ptr::null(),
                8 * PAGE,
                MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
                PAGE_READWRITE,
            );
            assert!(!p.is_null());
            let address = p as usize;
            // Actual concurrent SIGSEGVs, not simulated calls to the recovery routine.
            std::thread::scope(|scope| {
                for i in 0..8 {
                    scope.spawn(move || {
                        let _stack = crate::platform::signals::SignalStack::new().unwrap();
                        std::ptr::write_volatile((address + i * PAGE) as *mut u32, i as u32 + 1);
                    });
                }
            });
            let take = || {
                let mut pages = [std::ptr::null_mut(); 8];
                let (mut count, mut granularity) = (8, 0);
                assert_eq!(
                    GetWriteWatch(
                        1,
                        p,
                        8 * PAGE,
                        pages.as_mut_ptr(),
                        &mut count,
                        &mut granularity
                    ),
                    0
                );
                assert_eq!(granularity, 4096);
                pages[..count]
                    .iter()
                    .map(|v| *v as usize - address)
                    .collect::<Vec<_>>()
            };
            assert_eq!(take(), (0..8).map(|i| i * PAGE).collect::<Vec<_>>());
            assert!(take().is_empty());
            std::ptr::write_volatile((address + 3 * PAGE) as *mut u32, 99);
            assert_eq!(take(), vec![3 * PAGE]);
            let fd = libc::memfd_create(c"regaliant-io-test".as_ptr(), libc::MFD_CLOEXEC);
            assert!(fd >= 0);
            let bytes = [1u8, 2, 3, 4];
            assert_eq!(libc::write(fd, bytes.as_ptr().cast(), 4), 4);
            // Kernel copy_to_user returns EFAULT, without delivering SIGSEGV to this thread.
            assert_eq!(libc::pread(fd, p, 4, 0), -1);
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EFAULT)
            );
            let n = crate::mem::kernel_io(
                &|| "Linux protected I/O test".into(),
                address as u64,
                4,
                true,
                || {
                    let n = libc::pread(fd, p, 4, 0);
                    if n < 0 {
                        Err(std::io::Error::last_os_error())
                    } else {
                        Ok(n)
                    }
                },
            )
            .unwrap();
            assert_eq!(n, 4);
            assert_eq!(std::slice::from_raw_parts(p.cast::<u8>(), 4), bytes);
            assert_eq!(take(), vec![0]);
            assert_eq!(libc::close(fd), 0);
            assert_eq!(VirtualFree(p, 0, MEM_RELEASE), 1);
        }
    }

    #[test]
    fn fixed_collision_never_replaces_existing_memory() {
        unsafe {
            let p = VirtualAlloc(
                std::ptr::null(),
                PAGE,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
            );
            assert!(!p.is_null());
            std::ptr::write_volatile(p.cast::<u32>(), 0x12345678);
            assert!(VirtualAlloc(p, PAGE, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE).is_null());
            assert_eq!(std::ptr::read_volatile(p.cast::<u32>()), 0x12345678);
            assert_eq!(VirtualFree(p, 0, MEM_RELEASE), 1);
        }
    }
}
