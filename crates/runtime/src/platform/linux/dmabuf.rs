//! Section-backed guest memory owned by the GPU driver (`DS_LINUX_DMABUF=1`; the default
//! without an NVIDIA card, `linux_main`).
//!
//! Sections (`crate::sections`) are memfd-backed elsewhere, and the renderer imports their
//! alias views as host memory (VK_EXT_external_memory_host). On amdgpu (RADV) such imports are
//! userptr BOs: memfd pages cannot be imported at all, and private pages that can are checked
//! again at every submission. With ~1.9 GiB of guest memory imported that cost ~10 ms of
//! kernel time per submission and capped the game at ~4 fps on an RX 9060 XT; with the same
//! amount in driver-owned memory an empty submission took 0.03 ms instead of 5.4 (worst 86).
//!
//! Here a section is a list of chunks of host-visible (cached, coherent) Vulkan memory, each
//! made on its first mapping by a small Vulkan device of this module's own (guest memory is
//! reserved before the renderer exists) and exported as a dma-buf. Views mmap the chunks'
//! dma-bufs at their guest or alias addresses (`MAP_SHARED`: two views of the same offsets
//! share pages, as memfd views did). The renderer imports a chunk's dma-buf once and binds
//! buffers at offsets into it instead of importing host pointers (`gpu::vk::Ctx::import_host`
//! through `resolve`). Write tracking keeps using mprotect on guest views (userfaultfd WP is
//! not offered for dma-buf mappings; re-protection does not disturb these BOs).
use ash::vk;
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::sync::OnceLock;

/// Bytes per chunk: allocated whole on first use (the kernel zeroes them), so small enough
/// not to waste memory, large enough that few GPU imports straddle two (those fall back).
pub const CHUNK: u64 = 256 << 20;
/// Section handles this module hands out: `TAG | id` (never a file descriptor + 1).
const TAG: usize = 0x5eC0_0000_0000;
const TAG_MASK: usize = !0xffff_ffff;

struct Alloc {
    _entry: ash::Entry,
    _instance: ash::Instance,
    device: ash::Device,
    fd: ash::khr::external_memory_fd::Device,
    mem_type: u32,
    name: String,
}

struct Chunk {
    mem: vk::DeviceMemory,
    fd: i32,
    size: u64,
}

struct Section {
    size: u64,
    chunks: Vec<Option<Chunk>>,
}

static ALLOC: OnceLock<Result<Alloc, String>> = OnceLock::new();
static SECTIONS: Mutex<Vec<Option<Section>>> = Mutex::new(Vec::new());
/// Views: start -> (end, section id, section offset of the start).
static VIEWS: Mutex<BTreeMap<usize, (usize, u32, u64)>> = Mutex::new(BTreeMap::new());

/// Driver-owned section memory is on (`DS_LINUX_DMABUF=1`, set by `linux_main`).
pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("DS_LINUX_DMABUF").ok().as_deref() == Some("1") && ready().is_ok())
}

/// Makes the allocator (once): Ok, or why not.
pub fn ready() -> Result<(), String> {
    ALLOC.get_or_init(init).as_ref().map(|_| ()).map_err(|e| e.clone())
}

/// One line for the log.
pub fn describe() -> String {
    match ALLOC.get() {
        Some(Ok(a)) if on() => format!("driver-owned dma-buf chunks of {} MiB ({})", CHUNK >> 20, a.name),
        Some(Err(e)) => format!("memfd (dma-buf allocator unavailable: {e})"),
        _ => "memfd".into(),
    }
}

fn init() -> Result<Alloc, String> {
    unsafe {
        let entry = ash::Entry::load().map_err(|e| format!("loading Vulkan: {e}"))?;
        let app = vk::ApplicationInfo::default().application_name(c"dsport-guest-memory").api_version(vk::API_VERSION_1_3);
        let instance = entry.create_instance(&vk::InstanceCreateInfo::default().application_info(&app), None).map_err(|e| format!("vkCreateInstance: {e}"))?;
        let pdevs = instance.enumerate_physical_devices().map_err(|e| format!("devices: {e}"))?;
        let has = |pd: vk::PhysicalDevice, name: &std::ffi::CStr| {
            instance.enumerate_device_extension_properties(pd).unwrap_or_default().iter().any(|e| std::ffi::CStr::from_ptr(e.extension_name.as_ptr()) == name)
        };
        // The card the renderer takes: a discrete one first (it prefers NVIDIA, which keeps
        // memfd sections and never gets here).
        let pick = pdevs
            .iter()
            .copied()
            .filter(|&pd| has(pd, ash::khr::external_memory_fd::NAME) && has(pd, ash::ext::external_memory_dma_buf::NAME))
            .max_by_key(|&pd| (instance.get_physical_device_properties(pd).device_type == vk::PhysicalDeviceType::DISCRETE_GPU) as u8)
            .ok_or("no device exports dma-bufs")?;
        let props = instance.get_physical_device_properties(pick);
        let name = std::ffi::CStr::from_ptr(props.device_name.as_ptr()).to_string_lossy().into_owned();
        let prio = [1.0f32];
        let qci = [vk::DeviceQueueCreateInfo::default().queue_family_index(0).queue_priorities(&prio)];
        let exts = [ash::khr::external_memory_fd::NAME.as_ptr(), ash::ext::external_memory_dma_buf::NAME.as_ptr()];
        let device = instance.create_device(pick, &vk::DeviceCreateInfo::default().queue_create_infos(&qci).enabled_extension_names(&exts), None).map_err(|e| format!("vkCreateDevice: {e}"))?;
        // The memory type a dma-buf buffer may use: host-visible and coherent, cached if offered.
        let mut ebi = vk::ExternalMemoryBufferCreateInfo::default().handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let probe = device
            .create_buffer(&vk::BufferCreateInfo::default().size(CHUNK).usage(vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::STORAGE_BUFFER).push_next(&mut ebi), None)
            .map_err(|e| format!("probe buffer: {e}"))?;
        let bits = device.get_buffer_memory_requirements(probe).memory_type_bits;
        device.destroy_buffer(probe, None);
        let mp = instance.get_physical_device_memory_properties(pick);
        let hv = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        let find = |want: vk::MemoryPropertyFlags| {
            (0..mp.memory_type_count).find(|&i| bits & (1 << i) != 0 && mp.memory_types[i as usize].property_flags.contains(want) && !mp.memory_types[i as usize].property_flags.contains(vk::MemoryPropertyFlags::DEVICE_LOCAL))
        };
        let mem_type = find(hv | vk::MemoryPropertyFlags::HOST_CACHED)
            .or_else(|| find(hv))
            .ok_or("no host-visible memory type for dma-bufs")?;
        let fd = ash::khr::external_memory_fd::Device::new(&instance, &device);
        Ok(Alloc { _entry: entry, _instance: instance, device, fd, mem_type, name })
    }
}

fn alloc() -> Option<&'static Alloc> {
    ALLOC.get().and_then(|a| a.as_ref().ok())
}

thread_local! {
    static MEMFD_NEXT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Sections made inside `f` stay memfd-backed: dma-buf mappings cannot be executable (the
/// dma-buf filesystem is noexec: mmap with PROT_EXEC fails with EPERM), so the section that
/// holds modules' code (`crate::sections`, the anonymous one) keeps memfd.
pub fn memfd_for<T>(f: impl FnOnce() -> T) -> T {
    MEMFD_NEXT.with(|c| c.set(true));
    let r = f();
    MEMFD_NEXT.with(|c| c.set(false));
    r
}

/// Whether the section being made now uses this module (`os::CreateFileMappingW`).
pub fn wanted_now() -> bool {
    on() && !MEMFD_NEXT.with(|c| c.get())
}

/// Whether `h` is a section handle of this module.
pub fn is_handle(h: usize) -> bool {
    h & TAG_MASK == TAG
}

/// A new section of `size` bytes (no memory yet): its handle.
pub fn create(size: u64) -> Option<usize> {
    alloc()?;
    let n = size.div_ceil(CHUNK) as usize;
    let mut g = SECTIONS.lock();
    let id = g.len();
    g.push(Some(Section { size, chunks: (0..n).map(|_| None).collect() }));
    Some(TAG | id)
}

/// The section's handle was closed: its chunks are released (views still mapped keep their
/// pages through the dma-buf, as a closed file mapping's views keep theirs).
pub fn close(h: usize) {
    let Some(a) = alloc() else { return };
    let s = {
        let mut g = SECTIONS.lock();
        g.get_mut(h & !TAG_MASK).and_then(Option::take)
    };
    for c in s.into_iter().flat_map(|s| s.chunks).flatten() {
        unsafe {
            libc::close(c.fd);
            a.device.free_memory(c.mem, None);
        }
    }
}

/// A new chunk of `size` bytes: its memory and dma-buf fd.
fn new_chunk(a: &Alloc, size: u64) -> Result<(vk::DeviceMemory, i32), String> {
    unsafe {
        let mut exp = vk::ExportMemoryAllocateInfo::default().handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mem = a
            .device
            .allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(size).memory_type_index(a.mem_type).push_next(&mut exp), None)
            .map_err(|e| format!("allocating a {} MiB chunk: {e}", size >> 20))?;
        match a.fd.get_memory_fd(&vk::MemoryGetFdInfoKHR::default().memory(mem).handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)) {
            Ok(fd) => Ok((mem, fd)),
            Err(e) => {
                a.device.free_memory(mem, None);
                Err(format!("exporting a chunk: {e}"))
            }
        }
    }
}

// Spare chunks (`DS_DMABUF_SPARES`, 2 by default; 0: none). A chunk made when the title first maps
// its offsets cost the mapping thread the kernel's allocation and zeroing of 256 MiB (under memory
// pressure with reclaim too), under the sections' lock, which every import and placement takes
// through `resolve`: in walking runs the title's new chunks (~1 GiB in 20 s) and the biggest
// hitches came together (65 and 82 ms, the title's audio late as well; P519, 2026-12-03). A
// thread keeps spares made and their pages in place (one read through a mapping of its own: the
// driver fills a buffer's pages at its first fault), and a full-size chunk takes one.
fn spares_wanted() -> usize {
    static V: OnceLock<usize> = OnceLock::new();
    *V.get_or_init(|| std::env::var("DS_DMABUF_SPARES").ok().and_then(|v| v.parse().ok()).unwrap_or(2).min(8))
}
static SPARES: Mutex<Vec<(vk::DeviceMemory, i32)>> = Mutex::new(Vec::new());
static SPARE_CV: parking_lot::Condvar = parking_lot::Condvar::new();
/// [chunks made, of them from a spare, us of those made on the spot, the longest of those].
static CHUNK_STATS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Fills a chunk's pages now (a read through a mapping of its own, then unmapped).
fn populate(fd: i32, size: u64) {
    unsafe {
        let p = crate::platform::os::k_mmap(std::ptr::null_mut(), size as usize, libc::PROT_READ, libc::MAP_SHARED, fd, 0);
        if p != libc::MAP_FAILED {
            std::ptr::read_volatile(p as *const u8);
            crate::platform::os::k_munmap(p, size as usize);
        }
    }
}

/// Full-size chunks of the sections not made yet: spares beyond them would never be taken.
fn unmade_full() -> usize {
    let g = SECTIONS.lock();
    g.iter().flatten().map(|s| s.chunks.iter().enumerate().filter(|(i, c)| c.is_none() && CHUNK.min(s.size - *i as u64 * CHUNK) == CHUNK).count()).sum()
}

fn spare_thread() {
    let Some(a) = alloc() else { return };
    loop {
        {
            // (At most as many as chunks are left to make: guest memory's GTT is ~14 GB of the
            // card's 16.3 GB once the title has touched its direct memory, and spares past the
            // last chunk would hold 256 MiB each for nothing. Surplus ones go.)
            let want = spares_wanted().min(unmade_full());
            let mut g = SPARES.lock();
            while g.len() > want {
                let (mem, fd) = g.pop().expect("more than wanted");
                unsafe {
                    libc::close(fd);
                    a.device.free_memory(mem, None);
                }
            }
            if g.len() == want {
                SPARE_CV.wait_for(&mut g, std::time::Duration::from_secs(1));
                continue;
            }
        }
        match new_chunk(a, CHUNK) {
            Ok((mem, fd)) => {
                populate(fd, CHUNK);
                SPARES.lock().push((mem, fd));
            }
            Err(e) => {
                crate::warn!("guest memory: a spare chunk: {e}");
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
        }
    }
}

/// Chunk `i` of section `id`, made now if needed: (dma-buf fd, size).
fn chunk(id: usize, i: usize) -> Result<(i32, u64), String> {
    let a = alloc().ok_or("no allocator")?;
    let mut g = SECTIONS.lock();
    let s = g.get_mut(id).and_then(Option::as_mut).ok_or("no such section")?;
    if let Some(c) = &s.chunks[i] {
        return Ok((c.fd, c.size));
    }
    let size = CHUNK.min(s.size - i as u64 * CHUNK);
    CHUNK_STATS[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if size == CHUNK && spares_wanted() > 0 {
        static START: std::sync::Once = std::sync::Once::new();
        START.call_once(|| {
            let _ = std::thread::Builder::new().name("dmabuf-spares".into()).spawn(spare_thread);
        });
        let spare = SPARES.lock().pop();
        SPARE_CV.notify_one();
        if let Some((mem, fd)) = spare {
            CHUNK_STATS[1].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            s.chunks[i] = Some(Chunk { mem, fd, size });
            return Ok((fd, size));
        }
    }
    // (Made here, without the sections' lock: another thread's mapping may make it meanwhile.)
    drop(g);
    let t = std::time::Instant::now();
    let (mem, fd) = new_chunk(a, size)?;
    let us = t.elapsed().as_micros() as u64;
    CHUNK_STATS[2].fetch_add(us, std::sync::atomic::Ordering::Relaxed);
    CHUNK_STATS[3].fetch_max(us, std::sync::atomic::Ordering::Relaxed);
    let mut g = SECTIONS.lock();
    let s = g.get_mut(id).and_then(Option::as_mut).ok_or("no such section")?;
    if let Some(c) = &s.chunks[i] {
        unsafe {
            libc::close(fd);
            a.device.free_memory(mem, None);
        }
        return Ok((c.fd, c.size));
    }
    s.chunks[i] = Some(Chunk { mem, fd, size });
    Ok((fd, size))
}

/// The chunks' status line: how many were made, from spares, and the time the others took.
pub fn chunks_line() -> String {
    if !on() {
        return String::new();
    }
    let v: Vec<u64> = CHUNK_STATS.iter().map(|c| c.load(std::sync::atomic::Ordering::Relaxed)).collect();
    format!(
        "    guest memory chunks (dma-buf, {} MiB): {} made, {} from spares ({} kept, DS_DMABUF_SPARES); the {} made on the spot took {:.1} ms (longest {:.1} ms)\n",
        CHUNK >> 20,
        v[0],
        v[1],
        spares_wanted(),
        v[0] - v[1],
        v[2] as f64 / 1e3,
        v[3] as f64 / 1e3
    )
}

/// Maps [off, off+size) of section `h` at `addr` (0: anywhere) with `prot`; `fixed` is the
/// mmap flag that places it (MAP_FIXED or MAP_FIXED_NOREPLACE; 0 with `addr` 0). The address,
/// or None (errno set).
pub fn map(h: usize, addr: usize, off: u64, size: usize, prot: i32, fixed: i32) -> Option<usize> {
    let id = h & !TAG_MASK;
    // (Never executable: `memfd_for`.)
    let prot = prot & !libc::PROT_EXEC;
    let total = SECTIONS.lock().get(id).and_then(Option::as_ref).map(|s| s.size)?;
    if off + size as u64 > total {
        return None;
    }
    // (Anywhere: a placeholder first, then the pieces over it.)
    let (base, flags) = if addr == 0 {
        let p = unsafe { crate::platform::os::k_mmap(std::ptr::null_mut(), size, 0, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE, -1, 0) };
        if p == libc::MAP_FAILED {
            return None;
        }
        (p as usize, libc::MAP_FIXED)
    } else {
        (addr, fixed)
    };
    let mut done = 0usize;
    while done < size {
        let soff = off + done as u64;
        let i = (soff / CHUNK) as usize;
        let coff = soff % CHUNK;
        let (fd, csize) = match chunk(id, i) {
            Ok(c) => c,
            Err(e) => {
                crate::warn!("guest memory: {e}");
                unsafe { *libc::__errno_location() = libc::ENOMEM };
                break;
            }
        };
        let n = ((csize - coff) as usize).min(size - done);
        let p = unsafe { crate::platform::os::k_mmap((base + done) as *mut _, n, prot, libc::MAP_SHARED | flags, fd, coff as i64) };
        if p == libc::MAP_FAILED {
            break;
        }
        done += n;
    }
    if done < size {
        // (The pieces mapped so far: back to a placeholder, or gone when placed anywhere.)
        unsafe {
            if addr == 0 {
                crate::platform::os::k_munmap(base as *mut _, size);
            } else if done > 0 {
                crate::platform::os::k_mmap(base as *mut _, done, 0, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE | libc::MAP_FIXED, -1, 0);
            }
        }
        return None;
    }
    let mut v = VIEWS.lock();
    remove_views(&mut v, base, base + size);
    v.insert(base, (base + size, id as u32, off));
    drop(v);
    Some(base)
}

fn remove_views(v: &mut BTreeMap<usize, (usize, u32, u64)>, a: usize, e: usize) {
    let hit: Vec<(usize, (usize, u32, u64))> = v.range(..e).rev().take_while(|(_, (end, _, _))| *end > a).map(|(&s, &x)| (s, x)).collect();
    for (s, (end, id, off)) in hit {
        v.remove(&s);
        if s < a {
            v.insert(s, (a, id, off));
        }
        if end > e {
            v.insert(e, (end, id, off + (e - s) as u64));
        }
    }
}

/// Whether `a` lies in a view of this module: its protection can never include PROT_EXEC
/// (`os::VirtualAlloc`, `os::VirtualProtect` leave it out there).
pub fn is_view(a: usize) -> bool {
    VIEWS.lock().range(..=a).next_back().is_some_and(|(_, (e, _, _))| *e > a)
}

/// [a, e) no longer maps a section of this module (unmapped or replaced).
pub fn unmapped(a: usize, e: usize) {
    {
        let mut v = VIEWS.lock();
        remove_views(&mut v, a, e);
    }
}

/// Where host [ptr, ptr+size) lies in driver-owned memory, when one chunk holds it whole
/// (through adjacent views of consecutive offsets): (chunk key, dma-buf fd, offset in the
/// chunk, chunk size). None: not such memory, or across chunks (imported as host memory).
pub fn resolve(ptr: u64, size: u64) -> Option<((u32, u32), i32, u64, u64)> {
    if !on() || size == 0 {
        return None;
    }
    let (ptr, end) = (ptr as usize, (ptr + size) as usize);
    let (id, soff) = {
        let v = VIEWS.lock();
        let (&s, &(mut vend, id, off)) = v.range(..=ptr).next_back().filter(|(_, (e, _, _))| *e > ptr)?;
        let soff = off + (ptr - s) as u64;
        let mut next_off = off + (vend - s) as u64;
        while vend < end {
            let &(e2, id2, off2) = v.get(&vend)?;
            if id2 != id || off2 != next_off {
                return None;
            }
            next_off += (e2 - vend) as u64;
            vend = e2;
        }
        (id, soff)
    };
    let i = soff / CHUNK;
    if (soff + size - 1) / CHUNK != i {
        return None;
    }
    let g = SECTIONS.lock();
    let c = g.get(id as usize)?.as_ref()?.chunks.get(i as usize)?.as_ref()?;
    Some(((id, i as u32), c.fd, soff % CHUNK, c.size))
}

