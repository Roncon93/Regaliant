//! Kernel write watching for `MEM_WRITE_WATCH` allocations (`os::VirtualAlloc`): userfaultfd
//! async write-protect plus `PAGEMAP_SCAN` (Linux 6.7+), the technique Wine uses for
//! `GetWriteWatch`. Watched pages keep their full protection at the VMA level instead of
//! losing `PROT_WRITE`, so the GPU can import them: AMD's amdgpu userptr (RADV's
//! VK_EXT_external_memory_host) rejects any range holding a read-only page, which left the
//! mixed guest range unimportable and lost the device on RDNA. The kernel marks written
//! pages itself; a scan reports them and, for a reset, write-protects them again atomically.
//! `DS_LINUX_KERNEL_WRITE_WATCH=0` keeps the mprotect emulation.
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::OnceLock;

const PAGE: usize = 4096;
/// UFFD_FEATURE_WP_UNPOPULATED | UFFD_FEATURE_WP_ASYNC.
const FEATURES: u64 = (1 << 13) | (1 << 15);
/// PAGE_IS_WRITTEN.
const WRITTEN: u64 = 1 << 1;
const fn ioc(dir: u64, ty: u64, nr: u64, size: usize) -> libc::c_ulong {
    ((dir << 30) | ((size as u64) << 16) | (ty << 8) | nr) as libc::c_ulong
}
#[repr(C)]
#[derive(Default)]
struct Api { api: u64, features: u64, ioctls: u64 }
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Range { start: u64, len: u64 }
#[repr(C)]
#[derive(Default)]
struct Register { range: Range, mode: u64, ioctls: u64 }
#[repr(C)]
#[derive(Default)]
struct WriteProtect { range: Range, mode: u64 }
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct PageRegion { start: u64, end: u64, categories: u64 }
#[repr(C)]
#[derive(Default)]
struct Scan {
    size: u64, flags: u64, start: u64, end: u64, walk_end: u64, vec: u64,
    vec_len: u64, max_pages: u64, category_inverted: u64, category_mask: u64,
    category_anyof_mask: u64, return_mask: u64,
}
const API: libc::c_ulong = ioc(3, 0xaa, 0x3f, size_of::<Api>());
const REGISTER: libc::c_ulong = ioc(3, 0xaa, 0, size_of::<Register>());
const WRITEPROTECT: libc::c_ulong = ioc(3, 0xaa, 6, size_of::<WriteProtect>());
const SCAN: libc::c_ulong = ioc(3, b'f' as u64, 16, size_of::<Scan>());
/// UFFDIO_REGISTER_MODE_WP, UFFDIO_WRITEPROTECT_MODE_WP.
const MODE_WP: u64 = 2;
const PROTECT_WP: u64 = 1;
/// PM_SCAN_WP_MATCHING, PM_SCAN_CHECK_WPASYNC.
const SCAN_WP_MATCHING: u64 = 1;
const SCAN_CHECK_WPASYNC: u64 = 2;

pub struct Kww {
    uffd: OwnedFd,
    pagemap: std::fs::File,
}

static K: OnceLock<Result<Kww, String>> = OnceLock::new();

/// Guest ranges the GPU imported (`gpu::exec::import_once`), with a count each. Re-protecting
/// a page changes its PTE, which invalidates amdgpu's userptr BO over it: the next submission
/// then waits for the GPU and pins the pages again (50-70 ms spikes, and ~0.8 s frames, on an
/// RX 9060 XT). The GPU reads such pages in place, so a scan reports their writes without
/// re-protecting them: they stay reported as written while imported.
static IMPORTED: parking_lot::Mutex<std::collections::BTreeMap<(usize, usize), u32>> =
    parking_lot::Mutex::new(std::collections::BTreeMap::new());

/// Guest [a, e) was imported (`live`) or its import freed.
pub fn note_import(a: usize, e: usize, live: bool) {
    let mut g = IMPORTED.lock();
    if live {
        *g.entry((a, e)).or_default() += 1;
    } else if let Some(n) = g.get_mut(&(a, e)) {
        *n -= 1;
        if *n == 0 {
            g.remove(&(a, e));
        }
    }
}

/// [a, e) split at the imported ranges: (start, end, imported) pieces in order.
fn pieces(a: usize, e: usize) -> Vec<(usize, usize, bool)> {
    let g = IMPORTED.lock();
    let mut cover: Vec<(usize, usize)> = g.keys().filter(|&&(s, t)| s < e && t > a).map(|&(s, t)| (s.max(a), t.min(e))).collect();
    drop(g);
    cover.sort_unstable();
    let mut out = Vec::new();
    let mut at = a;
    for (s, t) in cover {
        if t <= at {
            continue;
        }
        if s > at {
            out.push((at, s, false));
        }
        out.push((s.max(at), t, true));
        at = t;
    }
    if at < e {
        out.push((at, e, false));
    }
    out
}

/// The kernel write watch, when the kernel offers it and it is not turned off.
pub fn get() -> Option<&'static Kww> {
    K.get_or_init(init).as_ref().ok()
}

/// One line for the log: which write watch `MEM_WRITE_WATCH` allocations use, and why.
pub fn describe() -> String {
    match K.get_or_init(init) {
        Ok(_) => "kernel (userfaultfd async WP + PAGEMAP_SCAN; pages stay GPU-importable)".into(),
        Err(why) => format!("mprotect ({why})"),
    }
}

fn last_error(op: &str) -> String {
    format!("{op}: {}", std::io::Error::last_os_error())
}

fn init() -> Result<Kww, String> {
    if std::env::var("DS_LINUX_KERNEL_WRITE_WATCH").ok().as_deref() == Some("0") {
        return Err("DS_LINUX_KERNEL_WRITE_WATCH=0".into());
    }
    // O_CLOEXEC | O_NONBLOCK | UFFD_USER_MODE_ONLY: allowed with vm.unprivileged_userfaultfd=0.
    let fd = unsafe { libc::syscall(libc::SYS_userfaultfd, libc::O_CLOEXEC | libc::O_NONBLOCK | 1) };
    if fd < 0 {
        return Err(last_error("userfaultfd(USER_MODE_ONLY)"));
    }
    let uffd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    let mut api = Api { api: 0xaa, features: FEATURES, ..Default::default() };
    if unsafe { libc::ioctl(uffd.as_raw_fd(), API, &mut api) } != 0 {
        return Err(last_error("UFFDIO_API async WP"));
    }
    if api.features & FEATURES != FEATURES {
        return Err("kernel lacks async/unpopulated WP".into());
    }
    let pagemap = std::fs::File::open("/proc/self/pagemap").map_err(|e| format!("pagemap: {e}"))?;
    Ok(Kww { uffd, pagemap })
}

impl Kww {
    /// Registers [a, a+len) for async write-protect (idempotent for this watch). Unpopulated
    /// pages count as protected; pages already present and never protected read as written.
    pub fn register(&self, a: usize, len: usize) -> bool {
        if len == 0 {
            return true;
        }
        let mut r = Register { range: Range { start: a as u64, len: len as u64 }, mode: MODE_WP, ..Default::default() };
        unsafe { libc::ioctl(self.uffd.as_raw_fd(), REGISTER, &mut r) == 0 }
    }

    /// Registers [a, a+len) and write-protects it: no page in it reads as written afterwards.
    pub fn protect(&self, a: usize, len: usize) -> bool {
        if !self.register(a, len) {
            return false;
        }
        let mut wp = WriteProtect { range: Range { start: a as u64, len: len as u64 }, mode: PROTECT_WP };
        unsafe { libc::ioctl(self.uffd.as_raw_fd(), WRITEPROTECT, &mut wp) == 0 }
    }

    /// Appends the pages of [a, e) written since they were last protected. `reset`
    /// write-protects them again in the same walk (writes after it count for the next scan).
    /// The range must lie in committed, registered memory.
    pub fn scan(&self, a: usize, e: usize, reset: bool, out: &mut Vec<usize>) -> bool {
        if !reset {
            return self.scan_piece(a, e, false, out);
        }
        // Imported pages are reported but never re-protected (`IMPORTED`).
        pieces(a, e).into_iter().all(|(s, t, imported)| self.scan_piece(s, t, !imported, out))
    }

    fn scan_piece(&self, a: usize, e: usize, reset: bool, out: &mut Vec<usize>) -> bool {
        let mut at = a as u64;
        let hi = e as u64;
        let mut regions = [PageRegion::default(); 128];
        while at < hi {
            let mut arg = Scan {
                size: size_of::<Scan>() as u64,
                flags: SCAN_CHECK_WPASYNC | if reset { SCAN_WP_MATCHING } else { 0 },
                start: at,
                end: hi,
                vec: regions.as_mut_ptr() as u64,
                vec_len: regions.len() as u64,
                category_mask: WRITTEN,
                return_mask: WRITTEN,
                ..Default::default()
            };
            let n = unsafe { libc::ioctl(self.pagemap.as_raw_fd(), SCAN, &mut arg) };
            if n < 0 || n as usize > regions.len() || arg.walk_end <= at || arg.walk_end > hi {
                return false;
            }
            for r in &regions[..n as usize] {
                out.extend((r.start as usize..r.end as usize).step_by(PAGE));
            }
            at = arg.walk_end;
        }
        true
    }
}
