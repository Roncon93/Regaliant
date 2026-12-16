//! Forwarded copies (`tune forward_copies`). The title fills its per-view
//! constant blocks (the graphics queue's 0x1008880010 at the courtyard gate:
//! a 4x4 matrix at +0xc0, image descriptors at +0xa00..+0xc00) with a small
//! compute kernel that copies CPU-staged words, `if (i < cb[0]) dst[i] =
//! src[i % cb[1]]` over 32-bit elements (cs 0x1008881200 in 01.007.000).
//! Draws then resolve descriptors and constants from the block, and the
//! command processor waited for the copy to complete on the GPU before each
//! draw that read a freshly copied block (~1 ms each, ~12 ms per frame at the
//! gate: FINDINGS.md 2026-10-14). The copy's result is known when it is
//! recorded (its control block and source are written by the CPU): later
//! reads of the destination by the graphics queue's command processor and
//! its parallel workers (stage preparations and their checks) take these
//! words instead of waiting. The copy itself still runs on the GPU in order.
//! An entry ends when other GPU work or a CP write touches its destination
//! (later in the stream: the words would be stale), when a reader finds a
//! word that is neither the destination's old word (the copy has not run)
//! nor the copied one (it has): the title's CPU rewrote it, or once its
//! batch completed: memory then holds the words, which are compared
//! (`STATS`); a destination whose copy did not land is not forwarded again
//! (unless a few words missed, or its inputs were unchanged: `completed`).

use parking_lot::{Mutex, RwLock};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use super::shaders::{Prepared, Resolved};

/// The words a copy leaves at `base` as the command processor computed them.
#[derive(Clone)]
struct Entry {
    id: u64,
    base: u64,
    words: Arc<[u32]>,
    /// The batch that performs the copy (0 while it is being recorded).
    seq: u64,
    program: u64,
    hash: u64,
    /// What it was computed from: the source's words and the control block.
    from: Inputs,
    /// The destination's words when the copy was recorded.
    old: Arc<[u32]>,
    /// The words of earlier copies into the same destination that the
    /// GPU may not have run yet when this one was recorded (at most
    /// EARLIER_MAX): memory holds one of them until this copy runs, which
    /// is not a sign of the title's rewrite (several copies into one block
    /// are recorded before the GPU runs the first; such reads had dropped
    /// the entry, and later readers waited for the GPU).
    earlier: Arc<[Arc<[u32]>]>,
    /// Diagnostics: how the dispatch bound its destination, the recording
    /// queue, and the home write-backs so far when it was recorded.
    how: &'static str,
    queue: Arc<str>,
    write_backs: u64,
    /// The flip it was recorded at (diagnostics).
    flip: u64,
    /// What readers take of it, shared (`LocalEntry`): a thread's copy of the entries holds one
    /// reference per entry instead of three (`with_local_span`).
    core: Arc<LocalEntry>,
}

/// A copy's inputs as read when it was recorded.
#[derive(Clone)]
pub struct Inputs {
    src: u64,
    stride: u64,
    src_words: Vec<u32>,
    cb: u64,
    count: u64,
    modulus: u64,
}

impl Inputs {
    /// The ranges `compute` read: the control block and the source's words.
    pub fn ranges(&self) -> [(u64, u64); 2] {
        [(self.cb, 8), (self.src, (self.src_words.len() as u64).saturating_sub(1) * self.stride + 4)]
    }
}

static ENTRIES: RwLock<Vec<Entry>> = RwLock::new(Vec::new());

static COUNT: AtomicUsize = AtomicUsize::new(0);
static GEN: AtomicU64 = AtomicU64::new(1);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
/// Where the live entries' destinations lie, [SPAN[0], SPAN[1]) (set with
/// every change of `ENTRIES`, under its lock): a read outside it and the
/// thread's held entries overlaps none, and `uncovered` answers without
/// making the thread's copy of the entries again (made again after every
/// change: ~1,400 a flip at the vista, ~3-4% of the graphics command
/// processor's time, 2026-10-28).
static SPAN: [AtomicU64; 2] = [AtomicU64::new(u64::MAX), AtomicU64::new(0)];

/// `SPAN` for the entries `g` (under the entries' lock).
fn note_span(g: &[Entry]) {
    let (lo, hi) = g.iter().fold((u64::MAX, 0u64), |(lo, hi), e| (lo.min(e.base), hi.max(e.base + 4 * e.words.len() as u64)));
    SPAN[0].store(lo, Ordering::Release);
    SPAN[1].store(hi, Ordering::Release);
}
/// At most this many entries live (the oldest goes first). 64 until 2026-11-26: entries retire
/// only with their batch, the GPU a frame behind, and the oldest (the per-view block's image
/// descriptors, read for each of its draws) went before their reads, which then waited for the
/// copy on the GPU (~2 ms a flip at 1080p in the tutorial courtyard on the AMD Linux machine).
const MAX_ENTRIES: usize = 1024;

/// [copies forwarded, entries ended by a later write, entries retired after
/// their batch, words served, stage reads that needed no wait thanks to
/// them, words compared equal after the copy ran, words still as before the
/// copy then (it did not land), copies not forwarded (inputs GPU work still
/// writes, odd formats or sizes), entries ended because a reader found the
/// title had rewritten the destination, words the title rewrote after the
/// copy ran, entries not compared because their destination lies in a
/// video-memory home].
pub static STATS: [AtomicU64; 11] = [const { AtomicU64::new(0) }; 11];

/// A copy kernel's words checked against memory once its batch completed
/// (`DS_FE2_CHECK_COPIES`). Never served to readers.
struct Check {
    id: u64,
    base: u64,
    words: Vec<u32>,
    /// The destination's words when the copy was recorded.
    old: Vec<u32>,
    /// Its batch (0 until submitted).
    seq: u64,
    /// What it checks (a worker's buffer update, or a copy left a dispatch:
    /// `add_check`) and the recording queue (diagnostics).
    what: &'static str,
    queue: Arc<str>,
}

static CHECKS: Mutex<Vec<Check>> = Mutex::new(Vec::new());
static CHECK_COUNT: AtomicUsize = AtomicUsize::new(0);
/// Live checks per 64 KiB page of their destinations, by a hash of the
/// page: a write whose pages all count 0 ends none (no lock taken).
static CHECK_PAGES: [std::sync::atomic::AtomicU32; 1024] = [const { std::sync::atomic::AtomicU32::new(0) }; 1024];

fn check_pages(base: u64, n: u64) -> impl Iterator<Item = &'static std::sync::atomic::AtomicU32> {
    let (first, last) = (base >> 16, (base + n.max(1) - 1) >> 16);
    // At most every slot once (a range over 1024 pages counts them all).
    let pages = (last - first + 1).min(1024);
    (0..pages).map(move |k| &CHECK_PAGES[((first + k).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 54) as usize])
}

fn check_untrack(c: &Check) {
    for slot in check_pages(c.base, 4 * c.words.len() as u64) {
        slot.fetch_sub(1, Ordering::AcqRel);
    }
}
/// At most this many checks wait for their batches (the oldest goes first).
const MAX_CHECKS: usize = 4096;
/// The workers' buffer updates: [recorded, words, words equal after their
/// batch completed, words still as before (it did not land), words other
/// than both (rewritten since), checks ended by a later write].
pub static CHECK_STATS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// Resource indices of a recognized copy kernel.
#[derive(Clone, Copy)]
struct Roles {
    src: usize,
    dst: usize,
    cb: usize,
}

/// The copy kernel's code hash once recognized (0: not yet).
static COPY_HASH: AtomicU64 = AtomicU64::new(0);

/// Recent copy-kernel dispatches of every queue (diagnostics of copies that
/// did not land): (queue, destination, bytes, flip), the newest last.
static RECENT_COPIES: Mutex<std::collections::VecDeque<(Arc<str>, u64, u64, u64)>> = Mutex::new(std::collections::VecDeque::new());

/// A dispatch of `p` on queue `queue` (`exec`, every queue): a copy
/// kernel's goes into `RECENT_COPIES` with its destination.
/// Whether `code_hash` is the copy kernel's (once a dispatch of it was recognized).
#[inline]
pub fn is_copy_hash(code_hash: u64) -> bool {
    code_hash != 0 && COPY_HASH.load(Ordering::Relaxed) == code_hash
}

pub fn note_dispatch(p: &Prepared, groups: [u32; 3], queue: &str) -> Option<(u64, u64)> {
    let h = COPY_HASH.load(Ordering::Acquire);
    if h == 0 || p.code_hash != h {
        return None;
    }
    let r = roles(p)?;
    let Some(Resolved::Buffer(dst)) = p.found.resources.get(r.dst) else { return None };
    let bytes = (groups[0] as u64 * 64).min(dst.num_records as u64) * 4;
    if copy_ring_on() {
        let e = &COPY_RING[(COPY_RING_AT.fetch_add(1, Ordering::Relaxed) % COPY_RING_LEN as u64) as usize];
        e[0].store(ring_queue_id(queue) + 1, Ordering::Relaxed);
        e[1].store(dst.base, Ordering::Relaxed);
        e[2].store(bytes, Ordering::Relaxed);
        e[3].store(super::FRAMES.load(Ordering::Relaxed), Ordering::Relaxed);
        return Some((dst.base, bytes));
    }
    let mut g = RECENT_COPIES.lock();
    if g.len() >= 512 {
        g.pop_front();
    }
    g.push_back((Arc::from(queue), dst.base, bytes, super::FRAMES.load(Ordering::Relaxed)));
    Some((dst.base, bytes))
}

/// `DS_COPY_RING=1` (on by default on Linux with AMD graphics, `linux_main::LINUX_AMD_DEFAULTS`; off elsewhere): `note_dispatch` writes `COPY_RING` (no lock, no allocation)
/// instead of `RECENT_COPIES`. Its step on the graphics workers' dispatches was 1.19 us of 4.0
/// (0.04 on the compute queues): a shared lock, an `Arc<str>` made and one freed a ring back,
/// whose lines are cold a flip later (tc48-1, P748, 2026-12-10).
fn copy_ring_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("DS_COPY_RING").ok().as_deref().map(str::trim) == Some("1"))
}

const COPY_RING_LEN: usize = 512;
/// `DS_COPY_RING=1`: recent copy-kernel dispatches, [queue id + 1 (0: empty), destination,
/// bytes, flip], slot `COPY_RING_AT % COPY_RING_LEN` the next (diagnostics: a slot may be read
/// mid-write).
static COPY_RING: [[AtomicU64; 4]; COPY_RING_LEN] = [const { [const { AtomicU64::new(0) }; 4] }; COPY_RING_LEN];
static COPY_RING_AT: AtomicU64 = AtomicU64::new(0);
/// `COPY_RING`'s queue names by id.
static COPY_RING_NAMES: Mutex<Vec<Arc<str>>> = Mutex::new(Vec::new());
thread_local! {
    /// This thread's last queue name and its `COPY_RING_NAMES` id.
    static RING_QUEUE: RefCell<Option<(Arc<str>, u64)>> = const { RefCell::new(None) };
}

fn ring_queue_id(queue: &str) -> u64 {
    RING_QUEUE.with(|c| {
        if let Some((n, id)) = c.borrow().as_ref() {
            if &**n == queue {
                return *id;
            }
        }
        let mut g = COPY_RING_NAMES.lock();
        let (name, id) = match g.iter().position(|n| &**n == queue) {
            Some(i) => (g[i].clone(), i as u64),
            None => {
                let n: Arc<str> = Arc::from(queue);
                g.push(n.clone());
                (n, g.len() as u64 - 1)
            }
        };
        drop(g);
        *c.borrow_mut() = Some((name, id));
        id
    })
}

/// The recent copies over [a, a+n) (`RECENT_COPIES`, or `COPY_RING`), newest first.
fn copies_over(a: u64, n: u64) -> String {
    if copy_ring_on() {
        let at = COPY_RING_AT.load(Ordering::Relaxed);
        let names = COPY_RING_NAMES.lock();
        let v: Vec<String> = (0..at.min(COPY_RING_LEN as u64))
            .map(|j| &COPY_RING[((at - 1 - j) % COPY_RING_LEN as u64) as usize])
            .map(|e| [e[0].load(Ordering::Relaxed), e[1].load(Ordering::Relaxed), e[2].load(Ordering::Relaxed), e[3].load(Ordering::Relaxed)])
            .filter(|c| c[0] != 0 && c[1] < a + n && a < c[1] + c[2])
            .take(8)
            .map(|c| format!("{} {:#x}+{:#x} at flip {}", names.get(c[0] as usize - 1).map_or("?", |s| &**s), c[1], c[2], c[3]))
            .collect();
        return if v.is_empty() { "none in the ring".into() } else { v.join("; ") };
    }
    let g = RECENT_COPIES.lock();
    let v: Vec<String> = g.iter().rev().filter(|c| c.1 < a + n && a < c.1 + c.2).take(8).map(|c| format!("{} {:#x}+{:#x} at flip {}", c.0, c.1, c.2, c.3)).collect();
    if v.is_empty() { "none in the ring".into() } else { v.join("; ") }
}

/// Recognition per program code hash (Some: the copy kernel).
static PROGRAMS: Mutex<Option<HashMap<u64, Option<Roles>>>> = Mutex::new(None);
/// (program hash, destination) pairs whose forwarded words once differed
/// from memory: not forwarded again.
static DISTRUSTED: Mutex<Option<HashSet<(u64, u64)>>> = Mutex::new(None);

thread_local! {
    /// This thread reads guest memory for the graphics queue.
    static HERE: Cell<bool> = const { Cell::new(false) };
    /// This thread reads guest memory for a compute queue (`enable_compute`).
    static COMPUTE: Cell<bool> = const { Cell::new(false) };
    /// This thread's copy of the entries (`Local`): the one all threads share for a generation,
    /// or its own with a held view.
    static LOCAL: RefCell<Option<Arc<Local>>> = const { RefCell::new(None) };
}

/// A copy of the entries: as of `generation`, [(base, bytes, copied words, old words, earlier
/// words)] in the entries' order, the span [lo, hi) they lie in, and their positions by base with
/// the longest one's bytes (`View::each_over`).
struct Local {
    generation: u64,
    entries: Vec<Arc<LocalEntry>>,
    span: (u64, u64),
    by_base: Vec<(u64, u32)>,
    longest: u64,
}

impl Local {
    fn build(generation: u64, entries: Vec<Arc<LocalEntry>>) -> Local {
        let span = entries.iter().fold((u64::MAX, 0), |(lo, hi), e| (lo.min(e.0), hi.max(e.0 + e.1)));
        let mut by_base: Vec<(u64, u32)> = entries.iter().enumerate().map(|(i, e)| (e.0, i as u32)).collect();
        by_base.sort_unstable();
        let longest = entries.iter().map(|e| e.1).max().unwrap_or(0);
        Local { generation, entries, span, by_base, longest }
    }
}

/// The latest generation's copy of the global entries, made by the first thread that reads after
/// a change and shared by the others (`with_local_span`).
static SHARED: Mutex<Option<Arc<Local>>> = Mutex::new(None);

/// A thread's copy of the entries as its readers look them up (`with_local_span`).
struct View<'a> {
    v: &'a [Arc<LocalEntry>],
    by_base: &'a [(u64, u32)],
    longest: u64,
}

impl View<'_> {
    /// Calls `f` with each entry overlapping [a, end), in the entries' order (as a scan of them
    /// would). Found by base: every reader looked through all of the entries, and readers take
    /// a few words at a time (`forward::overlay` and the scans like it were ~3% of the graphics
    /// command processor's samples, P78 2026-12-02).
    #[inline]
    fn each_over(&self, a: u64, end: u64, mut f: impl FnMut(&LocalEntry)) {
        const FEW: usize = 16;
        let scan = |f: &mut dyn FnMut(&LocalEntry)| {
            for e in self.v {
                if e.0 < end && a < e.0 + e.1 {
                    f(&**e);
                }
            }
        };
        if self.v.len() <= FEW {
            return scan(&mut f);
        }
        // (No entry below `from` reaches `a`: its base and the longest entry's bytes end at or
        // before it.)
        let from = self.by_base.partition_point(|&(b, _)| b.saturating_add(self.longest) <= a);
        let (mut hits, mut n) = ([0u32; FEW], 0);
        for &(b, i) in &self.by_base[from..] {
            if b >= end {
                break;
            }
            let e = &self.v[i as usize];
            if a < e.0 + e.1 {
                if n == FEW {
                    return scan(&mut f);
                }
                hits[n] = i;
                n += 1;
            }
        }
        hits[..n].sort_unstable();
        for &i in &hits[..n] {
            f(&*self.v[i as usize]);
        }
    }
}

/// Diagnostics (traced waits): the forwarding state over [a, a+n) as this
/// thread sees it.
pub fn describe(a: u64, n: u64) -> String {
    let here = HERE.with(|h| h.get());
    let global: Vec<String> = ENTRIES.read().iter().filter(|e| e.base < a + n && a < e.base + 4 * e.words.len() as u64).map(|e| format!("{:#x}+{:#x} batch {}", e.base, 4 * e.words.len(), e.seq)).collect();
    let local = if active() {
        with_local_span(|v, _| {
            let mut c = 0;
            v.each_over(a, a + n, |_| c += 1);
            c
        })
    } else {
        0
    };
    format!("forwarding here {here}, entries {} (global: {}), this thread's copy {local}", COUNT.load(Ordering::Acquire), if global.is_empty() { "none".to_string() } else { global.join(", ") })
}

/// The graphics command processor's own view while it records past a
/// parallel run (`Exec::past_begin`, `tune forward_held`): the run's workers
/// record earlier commands at the same time, so the copies it forwards meanwhile
/// stay its own (`entries`), and the global entries its writes end are only
/// hidden from it (`hidden`, by id); the stretch's commit publishes both
/// (`hold_commit`), its drop forgets them (`hold_drop`).
#[derive(Default)]
struct Held {
    entries: Vec<Entry>,
    hidden: Vec<u64>,
    /// Bumped at each change (this thread's view is cached by it and GEN).
    version: u64,
}

thread_local! {
    static HELD: RefCell<Option<Held>> = const { RefCell::new(None) };
}

/// Whether this thread records with a held view (`hold_begin`).
pub fn held() -> bool {
    HELD.with(|h| h.borrow().is_some())
}

/// A held stretch begins on this thread (the graphics CP past a run).
pub fn hold_begin() {
    HELD.with(|h| *h.borrow_mut() = Some(Held::default()));
}

/// The held stretch is committed: its entries become global (submitted with
/// its batches next, `submitted`) and the global entries its writes ended go.
pub fn hold_commit() {
    if let Some(held) = HELD.with(|h| h.borrow_mut().take()) {
        publish(held);
    }
}

/// A held stretch's entries become global and the global entries its
/// writes ended go (`hold_commit`).
fn publish(held: Held) {
    if held.entries.is_empty() && held.hidden.is_empty() {
        return;
    }
    let mut g = ENTRIES.write();
    g.retain(|e| !held.hidden.contains(&e.id));
    for e in held.entries {
        let end = e.base + 4 * e.words.len() as u64;
        g.retain(|x| !(x.base < end && e.base < x.base + 4 * x.words.len() as u64));
        if g.len() >= MAX_ENTRIES {
            g.remove(0);
        }
        g.push(e);
        HELD_STATS[1].fetch_add(1, Ordering::Relaxed);
    }
    COUNT.store(g.len(), Ordering::Release);
    note_span(&g);
    GEN.fetch_add(1, Ordering::AcqRel);
}

/// The held stretch is dropped (recorded again from where it began): what it
/// forwarded is forgotten, the global entries are as they were.
pub fn hold_drop() {
    if let Some(held) = HELD.with(|h| h.borrow_mut().take()) {
        HELD_STATS[2].fetch_add(held.entries.len() as u64, Ordering::Relaxed);
    }
}

/// [copies forwarded in held stretches, published at their commit, dropped].
pub static HELD_STATS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// The calling thread records for the graphics queue (its command processor
/// or one of its parallel workers): its reads may take forwarded words.
pub fn enable_here() {
    HERE.with(|h| h.set(true));
}

/// The calling thread records for a compute queue (its command processor or one of its parallel
/// workers): with `tune forward_compute`, a stage read that would wait for another queue's batch
/// does not when that batch is a submitted copy whose words memory already holds (`landed`).
/// Queue 0x38's and 0x50's dispatches waited 1-5 ms each for the per-view blocks' descriptors
/// (a buffer descriptor and samplers), which the graphics queue's copy kernel rewrites with the
/// same values every frame (walking at the benchmark save point, P526f, 2026-12-03; 8.25 ms a flip
/// of 0x50's workers in the backdrop stretch, P606). (Taking the forwarded words on every compute
/// read instead, each thread's copy of the entries made again at every submission, cost 0.5 fps
/// and 1.5 of the 1% low there: P527, four rounds of four.)
pub fn enable_compute() {
    COMPUTE.with(|c| c.set(true));
}

/// Whether this thread reads for a compute queue with `tune forward_compute` on.
#[inline]
pub fn compute_reader() -> bool {
    COMPUTE.with(|c| c.get()) && super::tune::forward_compute()
}

/// [compute queues' waits for another queue's batch left out (`landed`), waits checked].
pub static LANDED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Whether every one of `reads` (which batches in flight write) lies within copies of submitted
/// batches whose words guest memory already holds: what the reader would find after waiting for
/// them. A live entry means no later write over its destination was recorded on any queue
/// (`written` ends it), so the copy is the last writer there; an earlier copy still to run over
/// it, with other words, would show as memory not matching. Dword-aligned reads only.
pub fn landed(reads: &[(u64, u64)]) -> bool {
    if reads.is_empty() || COUNT.load(Ordering::Acquire) == 0 {
        return false;
    }
    LANDED[1].fetch_add(1, Ordering::Relaxed);
    let g = ENTRIES.read();
    let ok = reads.iter().all(|&(a, n)| {
        if a % 4 != 0 || n % 4 != 0 || !super::cp::guest_readable(a, n) {
            return false;
        }
        let end = a + n;
        let mut at = a;
        while at < end {
            // (Global entries do not overlap: `add` and `publish` end those a new one covers.)
            let hit = g.iter().find(|e| e.base <= at && at < e.base + 4 * e.words.len() as u64).and_then(|e| (e.seq != 0).then_some((e.base, &e.words)));
            let (base, words) = match hit {
                Some(x) => x,
                None => return false,
            };
            let hi = end.min(base + 4 * words.len() as u64);
            let k0 = ((at - base) / 4) as usize;
            for (j, x) in (at..hi).step_by(4).enumerate() {
                if unsafe { std::ptr::read_volatile(x as *const u32) } != words[k0 + j] {
                    return false;
                }
            }
            at = hi;
        }
        true
    });
    if ok {
        LANDED[0].fetch_add(1, Ordering::Relaxed);
    }
    ok
}

/// Whether reads on this thread may take forwarded words now (cheap).
#[inline]
pub fn active() -> bool {
    (COUNT.load(Ordering::Acquire) != 0 || HELD.with(|h| h.borrow().as_ref().is_some_and(|x| !x.entries.is_empty()))) && HERE.with(|h| h.get())
}

type LocalEntry = (u64, u64, Arc<[u32]>, Arc<[u32]>, Arc<[Arc<[u32]>]>);

/// Earlier copies' words an entry keeps (`Entry::earlier`).
const EARLIER_MAX: usize = 8;

/// Entries a write ended (`written`): destination, words, and their words
/// with their own earlier ones, for the next copy into that destination
/// (`add`).
static RECENT: Mutex<Vec<(u64, usize, Arc<[Arc<[u32]>]>)>> = Mutex::new(Vec::new());
const RECENT_MAX: usize = 16;

/// Whether guest memory's word `mem` at word `k` of an entry is one it can
/// hold before the entry's copy runs: the old word or an earlier copy's.
#[inline]
fn before_copy(old: &[u32], earlier: &[Arc<[u32]>], k: usize, mem: u32) -> bool {
    old.get(k) == Some(&mem) || earlier.iter().any(|e| e.get(k) == Some(&mem))
}

/// This thread's copy of the entries with the span they lie in (a read
/// outside it overlaps none: the entries are destinations within the
/// per-view block). Made again after every change of the entries (~720 copies a flip in the fight
/// at the benchmark spot): each reading thread took three references to each entry's words on
/// shared counts, and dropped as many, in every copy it made (`forward::overlay` ~4.6% of the
/// graphics command processor's samples, P114 2026-12-04). Now a copy takes one reference per
/// entry (`Entry::core`), and on AMD Linux the first reader after a change makes the
/// generation's copy for all (`SHARED`, `shared_on`).
fn with_local_span<R>(f: impl FnOnce(&View, (u64, u64)) -> R) -> R {
    // A held view's own generation is mixed in (its entries and hidden ones).
    let held_gen = HELD.with(|h| h.borrow().as_ref().map_or(0, |x| x.version.wrapping_add(1) << 40));
    let generation = GEN.load(Ordering::Acquire) ^ held_gen;
    LOCAL.with(|l| {
        let mut l = l.borrow_mut();
        if l.as_ref().is_none_or(|x| x.generation != generation) {
            *l = None;
            *l = Some(if held_gen == 0 && shared_on() { shared_copy(generation) } else {
                let g = ENTRIES.read();
                let entries: Vec<Arc<LocalEntry>> = HELD.with(|h| match h.borrow().as_ref() {
                    None => g.iter().map(|e| e.core.clone()).collect(),
                    Some(x) => x.entries
                        .iter()
                        .chain(g.iter().filter(|e| !x.hidden.contains(&e.id) && !x.entries.iter().any(|p| p.base < e.base + 4 * e.words.len() as u64 && e.base < p.base + 4 * p.words.len() as u64)))
                        .map(|e| e.core.clone())
                        .collect(),
                });
                Arc::new(Local::build(generation, entries))
            });
        }
        let l = l.as_ref().expect("this thread's copy");
        f(&View { v: &l.entries, by_base: &l.by_base, longest: l.longest }, l.span)
    })
}

/// Whether readers share one copy of the global entries per generation (`SHARED`): on by
/// default for AMD on Linux (`SHARED_DEFAULT`, set by `vk`; P542 against P541 at the benchmark spot,
/// 3 pairs: 57.87 / 41.6 against 57.67 / 40.6, late fight frames 89 against 102, 2026-12-04),
/// `DS_FORWARD_SHARED=0` off, `=1` on. Elsewhere each thread makes its own, as before.
fn shared_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| match std::env::var("DS_FORWARD_SHARED").ok().as_deref() {
        Some("0") => false,
        Some("1") => true,
        _ => SHARED_DEFAULT.load(Ordering::Relaxed),
    })
}
pub static SHARED_DEFAULT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The global entries' copy for `generation` or a later one (`SHARED`).
fn shared_copy(generation: u64) -> Arc<Local> {
    let mut s = SHARED.lock();
    if let Some(x) = s.as_ref().filter(|x| x.generation >= generation) {
        return x.clone();
    }
    let g = ENTRIES.read();
    // (Read under the entries' lock: every change bumps it under their write lock.)
    let now = GEN.load(Ordering::Acquire);
    let copy = Arc::new(Local::build(now, g.iter().map(|e| e.core.clone()).collect()));
    drop(g);
    let old = s.replace(copy.clone());
    drop(s);
    drop(old);
    copy
}

/// The entry at `base` is stale: a reader found a destination word that is
/// neither the old nor the copied one (the title's CPU rewrote it).
fn drop_stale(base: u64) {
    let in_held = HELD.with(|h| {
        let mut h = h.borrow_mut();
        let Some(x) = h.as_mut() else { return false };
        let before = x.entries.len();
        x.entries.retain(|e| e.base != base);
        if x.entries.len() != before {
            x.version += 1;
            true
        } else {
            false
        }
    });
    if in_held {
        STATS[8].fetch_add(1, Ordering::Relaxed);
        return;
    }
    let mut g = ENTRIES.write();
    let before = g.len();
    if trace_on(base, 4) {
        trace_life(format_args!("entry at {base:#x} dropped as stale (a word neither old nor copied)"));
    }
    g.retain(|e| e.base != base);
    if g.len() != before {
        STATS[8].fetch_add(1, Ordering::Relaxed);
        COUNT.store(g.len(), Ordering::Release);
        note_span(&g);
        GEN.fetch_add(1, Ordering::AcqRel);
    }
}

/// The word a reader takes at `addr` (4-byte aligned) given `mem`, what
/// guest memory holds there: the copied word while memory still holds the
/// destination's old word (the copy has not run) or that word itself.
#[inline]
pub fn word_or(addr: u64, mem: u32) -> u32 {
    if !active() {
        return mem;
    }
    let hit = with_local_span(|v, (lo, hi)| {
        if addr < lo || hi <= addr {
            return None;
        }
        let mut hit = None;
        v.each_over(addr, addr + 1, |e| {
            if hit.is_none() {
                let k = ((addr - e.0) / 4) as usize;
                hit = Some((e.0, e.2[k], before_copy(&e.3, &e.4, k, mem)));
            }
        });
        hit
    });
    match hit {
        Some((_, w, known)) if mem == w || known => {
            STATS[3].fetch_add(1, Ordering::Relaxed);
            w
        }
        Some((base, ..)) => {
            drop_stale(base);
            mem
        }
        None => mem,
    }
}

/// Replaces the words of `out` (read at `addr` from guest memory) that
/// entries cover, entry by entry: all of an entry's words in range, or none
/// when one of them shows the title rewrote the destination (the entry ends).
pub fn overlay(addr: u64, out: &mut [u32]) {
    if !active() {
        return;
    }
    let end = addr + 4 * out.len() as u64;
    let mut stale = Vec::new();
    let n = with_local_span(|v, (lo, hi)| {
        if end <= lo || hi <= addr {
            return 0;
        }
        let mut n = 0u64;
        v.each_over(addr, end, |(base, bytes, words, old, earlier)| {
            let (lo, hi) = (addr.max(*base), end.min(base + bytes));
            if lo >= hi {
                return;
            }
            let ok = (lo..hi).step_by(4).all(|a| {
                let (i, k) = (((a - addr) / 4) as usize, ((a - base) / 4) as usize);
                out[i] == words[k] || before_copy(old, earlier, k, out[i])
            });
            if !ok {
                stale.push(*base);
                return;
            }
            for a in (lo..hi).step_by(4) {
                out[((a - addr) / 4) as usize] = words[((a - base) / 4) as usize];
                n += 1;
            }
        });
        n
    });
    for base in stale {
        drop_stale(base);
    }
    if n > 0 {
        STATS[3].fetch_add(n, Ordering::Relaxed);
    }
}

/// `reads` without the parts entries cover (the reader took the forwarded
/// words there, so GPU work writing them need not complete first). None:
/// nothing covered (use `reads` as they are).
pub fn uncovered(reads: &[(u64, u64)]) -> Option<Vec<(u64, u64)>> {
    if !active() {
        return None;
    }
    // Reads outside every entry need not make this thread's copy. (A span
    // read while it changes can only miss a cover: the reads are then
    // waited for as without forwarding.)
    let (lo, hi) = (SPAN[0].load(Ordering::Acquire), SPAN[1].load(Ordering::Acquire));
    let held = HELD.with(|h| h.borrow().as_ref().is_some_and(|x| x.entries.iter().any(|e| reads.iter().any(|&(a, n)| e.base < a + n && a < e.base + 4 * e.words.len() as u64))));
    if !held && !reads.iter().any(|&(a, n)| a < hi && lo < a + n) {
        return None;
    }
    with_local_span(|v, (lo, hi)| {
        let over_any = |a: u64, n: u64| {
            let mut any = false;
            v.each_over(a, a + n, |_| any = true);
            any
        };
        if !reads.iter().any(|&(a, n)| a < hi && lo < a + n && over_any(a, n)) {
            return None;
        }
        let mut out = Vec::with_capacity(reads.len());
        let mut covered = 0u64;
        // The entries over one read, clipped to it (one buffer for all: this
        // allocated a vector per read and entry, ~1.6% of the graphics
        // command processor's time at the vista, 2026-10-28).
        let mut over: Vec<(u64, u64)> = Vec::new();
        for &(a, n) in reads {
            let end = a + n;
            over.clear();
            v.each_over(a, end, |e| over.push((e.0.max(a), (e.0 + e.1).min(end))));
            if over.is_empty() {
                out.push((a, n));
                continue;
            }
            // Pieces of [a, end) outside every entry, in order.
            over.sort_unstable();
            let (mut at, before) = (a, out.len());
            for &(s, e) in &over {
                if s > at {
                    out.push((at, s - at));
                }
                at = at.max(e);
            }
            if at < end {
                out.push((at, end - at));
            }
            if out.len() == before {
                covered += 1;
            }
        }
        STATS[4].fetch_add(covered, Ordering::Relaxed);
        Some(out)
    })
}

/// GPU work or a CP write recorded later in the stream writes [a, a + n):
/// entries it overlaps end.
#[track_caller]
pub fn written(a: u64, n: u64) {
    if n != 0 && CHECK_COUNT.load(Ordering::Acquire) != 0 && (n > 1024 << 16 || check_pages(a, n).any(|slot| slot.load(Ordering::Acquire) != 0)) {
        let mut g = CHECKS.lock();
        let before = g.len();
        g.retain(|c| {
            let keep = !(c.base < a + n && a < c.base + 4 * c.words.len() as u64);
            if !keep {
                check_untrack(c);
            }
            keep
        });
        CHECK_STATS[5].fetch_add((before - g.len()) as u64, Ordering::Relaxed);
        CHECK_COUNT.store(g.len(), Ordering::Release);
    }
    if n == 0 {
        return;
    }
    // A held view: its own entries end; global ones are hidden from it.
    let handled = HELD.with(|h| {
        let mut h = h.borrow_mut();
        let Some(x) = h.as_mut() else { return false };
        let hit = |b: u64, len: usize| b < a + n && a < b + 4 * len as u64;
        let before = x.entries.len();
        x.entries.retain(|e| !hit(e.base, e.words.len()));
        let mut changed = x.entries.len() != before;
        if COUNT.load(Ordering::Acquire) != 0 {
            for e in ENTRIES.read().iter().filter(|e| hit(e.base, e.words.len())) {
                if !x.hidden.contains(&e.id) {
                    x.hidden.push(e.id);
                    changed = true;
                }
            }
        }
        if changed {
            x.version += 1;
            STATS[1].fetch_add(1, Ordering::Relaxed);
        }
        true
    });
    if handled || COUNT.load(Ordering::Acquire) == 0 {
        return;
    }
    // (Most writes end no entry: looked for under the read lock first. Every written range of
    // every recording thread took the write lock and walked the entries, ~2% of the graphics
    // workers' busy samples at Castlewall, 2026-11-16 night; an entry added meanwhile is one
    // the write lock would have seen only by the same race.)
    if super::tune::lane() && !ENTRIES.read().iter().any(|e| e.base < a + n && a < e.base + 4 * e.words.len() as u64) {
        return;
    }
    let mut g = ENTRIES.write();
    let before = g.len();
    if trace_on(a, n) {
        for e in g.iter().filter(|e| e.base < a + n && a < e.base + 4 * e.words.len() as u64) {
            trace_end(e.base, 4 * e.words.len() as u64, e.seq, a, n);
        }
    }
    if super::tune::forward_earlier() {
        // The next copy into the same destination takes them as words memory
        // may hold before it runs (usually this write is that copy's own).
        let mut r = RECENT.lock();
        for e in g.iter().filter(|e| e.base < a + n && a < e.base + 4 * e.words.len() as u64) {
            r.retain(|x| x.0 != e.base);
            let mut v: Vec<Arc<[u32]>> = e.earlier.iter().cloned().collect();
            v.push(e.words.clone());
            if v.len() > EARLIER_MAX {
                v.drain(..v.len() - EARLIER_MAX);
            }
            r.push((e.base, e.words.len(), v.into()));
            if r.len() > RECENT_MAX {
                r.remove(0);
            }
        }
    }
    // (Census, `DS_HS_CENSUS`: entries this write covers only in part, and the words of
    // theirs it leaves, which ending the whole entry drops: readers then wait for the copy.)
    if super::hscensus::on() {
        for e in g.iter().filter(|e| e.base < a + n && a < e.base + 4 * e.words.len() as u64) {
            let (lo, hi) = (e.base, e.base + 4 * e.words.len() as u64);
            let (cl, ch) = (lo.max(a), hi.min(a + n));
            let left = (hi - lo - (ch - cl)) / 4;
            if left > 0 {
                PARTIAL_ENDS[0].fetch_add(1, Ordering::Relaxed);
                PARTIAL_ENDS[1].fetch_add(left, Ordering::Relaxed);
            } else {
                PARTIAL_ENDS[2].fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    g.retain(|e| !(e.base < a + n && a < e.base + 4 * e.words.len() as u64));
    let ended = before - g.len();
    if ended > 0 {
        STATS[1].fetch_add(ended as u64, Ordering::Relaxed);
        COUNT.store(g.len(), Ordering::Release);
        note_span(&g);
        GEN.fetch_add(1, Ordering::AcqRel);
    }
}

/// `DS_TRACE_FORWARD` (a destination range) from `DS_TRACE_NOTE_FROM` (a
/// flip) on: whether a write over [a, a+n) is traced.
fn trace_on(a: u64, n: u64) -> bool {
    static AT: std::sync::OnceLock<(u64, u64, u64)> = std::sync::OnceLock::new();
    let (lo, hi, from) = *AT.get_or_init(|| {
        let v = std::env::var("DS_TRACE_FORWARD").unwrap_or_default();
        let num = |x: &str| u64::from_str_radix(x.trim().trim_start_matches("0x"), 16).ok();
        let (lo, hi) = match v.split_once('-') {
            Some((x, y)) => (num(x).unwrap_or(0), num(y).unwrap_or(0)),
            None => num(&v).map_or((0, 0), |x| (x, x + 1)),
        };
        let from = std::env::var("DS_TRACE_NOTE_FROM").ok();
        (lo, hi, if from.as_deref() == Some("sync") { u64::MAX } else { from.and_then(|v| v.parse().ok()).unwrap_or(0) })
    });
    // `DS_TRACE_NOTE_FROM=sync`: while `tune trace_sync` traces waits.
    let now = if from == u64::MAX { super::tune::get_trace_sync() } else { super::FRAMES.load(Ordering::Relaxed) >= from };
    lo != 0 && a < hi && lo < a.saturating_add(n) && now
}

/// An entry a later write ended (`trace_on`), with the caller of `written`
/// (who wrote).
#[track_caller]
fn trace_end(base: u64, bytes: u64, seq: u64, a: u64, n: u64) {
    let l = std::panic::Location::caller();
    trace_life(format_args!("entry {base:#x}+{bytes:#x} (batch {seq}) ended by a write of {a:#x}+{n:#x} (at {}:{})", l.file(), l.line()));
}

/// The first 300 traced entry events (`trace_on`), with the thread and flip.
fn trace_life(what: std::fmt::Arguments) {
    static N: AtomicU64 = AtomicU64::new(0);
    if N.fetch_add(1, Ordering::Relaxed) < 300 {
        crate::info!("forward: {what} (flip {})", super::FRAMES.load(Ordering::Relaxed));
    }
}

/// The copy kernel's roles, if the program is it (cached by code hash).
/// `p` is the copy kernel (profiling: its dispatch steps apart).
pub fn is_copy_kernel(p: &Prepared) -> bool {
    roles(p).is_some()
}

/// `DS_COPY_SKIP=1` (default with AMD on Linux, `set_skip_default`; 0 off): the graphics command processor leaves out a copy-kernel
/// dispatch whose words guest memory already holds, nothing earlier in program order still to
/// write its destination (`Exec::dispatch_inner`): no binding, dispatch, write notes or forwarded
/// entry. (The cks-1 census on the Steam machine, P5883, 2026-12-09: ~230 copies a flip on the
/// graphics command processor at 5.3 us each, ~1.2 ms of its serial time, forwarding 2.2 us and
/// binding 1.8 us of each; their words matched what the GPU wrote in all 406,114 copies.)
pub fn skip_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("DS_COPY_SKIP").ok().map_or(SKIP_DEFAULT.load(Ordering::Acquire), |v| v.trim() == "1");
        if on {
            crate::info!("gpu: copy-kernel dispatches whose words memory already holds are left out (`DS_COPY_SKIP`; 0 off)");
        }
        on
    })
}

/// `skip_on`'s default (`set_skip_default`).
static SKIP_DEFAULT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// AMD on Linux (`vk::init`): `skip_on` on unless `DS_COPY_SKIP` says otherwise.
pub fn set_skip_default() {
    SKIP_DEFAULT.store(true, Ordering::Release);
}

/// `skip_on`: [copies checked, left out, not computed (inputs still written or odd shapes),
/// their destination still to be written (pending or in-flight work, a CP write, a home, a
/// resident shadow or a live entry), their words not memory's].
pub static SKIP: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// Whether a live entry (global, or this thread's held view's) overlaps [base, base + bytes).
/// (Only the graphics command processor's thread adds them.)
pub fn overlaps_entries(base: u64, bytes: u64) -> bool {
    let end = base + bytes;
    let ov = |e: &Entry| e.base < end && base < e.base + 4 * e.words.len() as u64;
    if HELD.with(|h| h.borrow().as_ref().is_some_and(|x| x.entries.iter().any(ov))) {
        return true;
    }
    if COUNT.load(Ordering::Acquire) == 0 || end <= SPAN[0].load(Ordering::Acquire) || base >= SPAN[1].load(Ordering::Acquire) {
        return false;
    }
    ENTRIES.read().iter().any(ov)
}

/// Whether guest memory at `base` holds `words` now.
pub fn holds(base: u64, words: &[u32]) -> bool {
    if !super::cp::guest_readable(base, 4 * words.len() as u64) {
        return false;
    }
    let mut buf = [0u32; 64];
    for (k, part) in words.chunks(64).enumerate() {
        let b = &mut buf[..part.len()];
        unsafe { read_words(base + 256 * k as u64, b) };
        if b != part {
            return false;
        }
    }
    true
}

thread_local! {
    /// This thread's memo of `PROGRAMS` (a program's role never changes once recognized): the
    /// global map's lock and SipHash only at a thread's first sight of a program. Each stage
    /// prepared asked under that lock, every command processor at once (2026-11-29).
    static ROLES_MEMO: std::cell::RefCell<super::fx::Map<u64, Option<Roles>>> = std::cell::RefCell::new(Default::default());
}

fn roles(p: &Prepared) -> Option<Roles> {
    let insts = &p.found.insts;
    let key = p.code_hash;
    if let Some(r) = ROLES_MEMO.with(|m| m.borrow().get(&key).copied()) {
        return r;
    }
    let known = PROGRAMS.lock().get_or_insert_with(HashMap::new).get(&key).copied();
    if let Some(r) = known {
        ROLES_MEMO.with(|m| m.borrow_mut().insert(key, r));
        return r;
    }
    let r = recognize(insts, &p.found.tr.plan);
    if r.is_some() {
        COPY_HASH.store(key, Ordering::Release);
        crate::info!("gpu: cs {:#x} (code hash {key:#018x}) is a guarded modulo copy: its results are forwarded to later reads (`tune forward_copies`)", p.addr);
    }
    PROGRAMS.lock().get_or_insert_with(HashMap::new).insert(key, r);
    ROLES_MEMO.with(|m| m.borrow_mut().insert(key, r));
    r
}

/// `if (i < cb[0]) dst[i] = src[i % cb[1]]`, as the title's compiler emits
/// it for 64-lane groups (the unsigned remainder through a reciprocal),
/// with nothing else touching memory.
fn recognize(insts: &[rdna::Inst], plan: &rdna::analysis::Plan) -> Option<Roles> {
    const SEQUENCE: [&str; 26] = [
        "v_lshl_add_u32",
        "s_buffer_load_dword",
        "v_cmpx_gt_u32",
        "s_cbranch_execz",
        "s_buffer_load_dword",
        "v_cvt_f32_u32",
        "s_sub_i32",
        "v_rcp_iflag_f32",
        "v_mul_f32",
        "v_cvt_u32_f32",
        "v_readfirstlane_b32",
        "s_mul_i32",
        "s_mul_hi_u32",
        "v_add_u32",
        "v_mul_hi_u32",
        "v_mul_lo_u32",
        "v_sub_u32",
        "v_cmp_le_u32",
        "v_subrev_u32",
        "v_cndmask_b32",
        "v_cmp_le_u32",
        "v_subrev_u32",
        "v_cndmask_b32",
        "buffer_load_format_x",
        "buffer_store_format_x",
        "s_endpgm",
    ];
    let body: Vec<&rdna::Inst> = insts.iter().filter(|i| !matches!(i.name(), Some("s_inst_prefetch" | "s_waitcnt" | "s_nop"))).collect();
    if body.len() != SEQUENCE.len() || body.iter().zip(SEQUENCE).any(|(i, s)| i.name() != Some(s)) {
        return None;
    }
    // The control block's two words at offsets 0 and 4 of one descriptor.
    let (l0, l1) = (body[1], body[4]);
    if l0.smem_sbase() != l1.smem_sbase() || l0.smem_offset() != 0 || l1.smem_offset() != 4 {
        return None;
    }
    let cb = plan.inst_res.get(&l0.pc)?.0;
    let src = plan.inst_res.get(&body[23].pc)?.0;
    let dst = plan.inst_res.get(&body[24].pc)?.0;
    (cb != src && cb != dst && src != dst && plan.resources.get(dst)?.written && !plan.resources.get(src)?.written).then_some(Roles { src, dst, cb })
}

/// Formats a copy moves unchanged: 32_UINT, 32_SINT, 32_FLOAT.
fn plain32(format: u8) -> bool {
    matches!(format, 20..=22)
}

/// Reads guest words [a, a + 4 * out.len()) (4-byte aligned, readable) as
/// the title may be writing them: volatile loads of 16 bytes where they fit
/// (each 4-byte word whole, as a word-at-a-time read would see it), the
/// rest a word at a time.
unsafe fn read_words(a: u64, out: &mut [u32]) {
    let mut k = 0usize;
    // (To a 16-byte boundary first: aligned vector loads.)
    while k < out.len() && (a + 4 * k as u64) % 16 != 0 {
        out[k] = unsafe { std::ptr::read_volatile((a + 4 * k as u64) as *const u32) };
        k += 1;
    }
    while k + 4 <= out.len() {
        let q = unsafe { std::ptr::read_volatile((a + 4 * k as u64) as *const [u32; 4]) };
        out[k..k + 4].copy_from_slice(&q);
        k += 4;
    }
    while k < out.len() {
        out[k] = unsafe { std::ptr::read_volatile((a + 4 * k as u64) as *const u32) };
        k += 1;
    }
}

/// The words a dispatch of `p` with `groups` (64-lane groups along X) will
/// leave at its destination, when `p` is the copy kernel and its control
/// block and source can be read now (`busy`: GPU work or a deferred CP write
/// still writes one of those ranges). (destination base, words).
pub fn compute(p: &Prepared, groups: [u32; 3], local: [u32; 3], busy: impl Fn(&[(u64, u64)]) -> bool) -> Option<(u64, Vec<u32>, Inputs)> {
    let r = roles(p)?;
    let buf = |i: usize| match p.found.resources.get(i) {
        Some(Resolved::Buffer(v)) => Some(*v),
        _ => None,
    };
    let (src, dst, cb) = (buf(r.src)?, buf(r.dst)?, buf(r.cb)?);
    if DISTRUSTED.lock().as_ref().is_some_and(|d| d.contains(&(p.code_hash, dst.base))) {
        return None;
    }
    let refuse = || {
        STATS[7].fetch_add(1, Ordering::Relaxed);
        None
    };
    if local != [64, 1, 1] || groups[1] != 1 || groups[2] != 1 || !plain32(src.format) || !plain32(dst.format) || dst.stride != 4 || src.stride < 4 || src.add_tid || dst.add_tid {
        return refuse();
    }
    if !super::cp::guest_readable(cb.base, 8) {
        return refuse();
    }
    let n = unsafe { std::ptr::read_volatile(cb.base as *const u32) } as u64;
    let m = unsafe { std::ptr::read_volatile((cb.base + 4) as *const u32) } as u64;
    let count = n.min(groups[0] as u64 * 64).min(dst.num_records as u64);
    let in_src = m.min(src.num_records as u64);
    if m == 0 || count == 0 || count > 1 << 16 || in_src > 1 << 16 {
        return refuse();
    }
    let src_bytes = (in_src - 1) * src.stride as u64 + 4;
    let inputs = [(cb.base, 8), (src.base, src_bytes)];
    if busy(&inputs) || super::homes::any_stale(&inputs) || !super::cp::guest_readable(src.base, src_bytes) {
        trace_refusal(dst.base, 4 * count, &inputs, &busy);
        return refuse();
    }
    let src_words: Vec<u32> = if src.stride == 4 {
        let mut v = vec![0u32; in_src as usize];
        unsafe { read_words(src.base, &mut v) };
        v
    } else {
        (0..in_src).map(|j| unsafe { std::ptr::read_volatile((src.base + j * src.stride as u64) as *const u32) }).collect()
    };
    // dst[i] = src[i % m], zero past the source's records: the source's
    // words a period at a time (a division per word was most of this).
    let mut words: Vec<u32> = Vec::with_capacity(count as usize);
    while (words.len() as u64) < count {
        let k = (count - words.len() as u64).min(m) as usize;
        let have = k.min(src_words.len());
        words.extend_from_slice(&src_words[..have]);
        words.resize(words.len() + (k - have), 0);
    }
    Some((dst.base, words, Inputs { src: src.base, stride: src.stride as u64, src_words, cb: cb.base, count: n, modulus: m }))
}

/// `DS_TRACE_FORWARD=<hex address>[-<hex end>]`: the first 60 copies into
/// the range that could not be forwarded, with which input was still
/// written (diagnosis: what a reader of the copy then waits for).
fn trace_refusal(dst: u64, bytes: u64, inputs: &[(u64, u64); 2], busy: &impl Fn(&[(u64, u64)]) -> bool) {
    static AT: std::sync::OnceLock<(u64, u64)> = std::sync::OnceLock::new();
    let (lo, hi) = *AT.get_or_init(|| {
        let v = std::env::var("DS_TRACE_FORWARD").unwrap_or_default();
        let num = |x: &str| u64::from_str_radix(x.trim().trim_start_matches("0x"), 16).ok();
        match v.split_once('-') {
            Some((a, b)) => (num(a).unwrap_or(0), num(b).unwrap_or(0)),
            None => num(&v).map_or((0, 0), |x| (x, x + 1)),
        }
    });
    if lo == 0 || dst >= hi || dst + bytes <= lo {
        return;
    }
    // From `DS_TRACE_NOTE_FROM` (a flip) on, as the write-note trace.
    static FROM: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    if super::FRAMES.load(Ordering::Relaxed) < *FROM.get_or_init(|| std::env::var("DS_TRACE_NOTE_FROM").ok().and_then(|v| v.parse().ok()).unwrap_or(0)) {
        return;
    }
    static N: AtomicU64 = AtomicU64::new(0);
    if N.fetch_add(1, Ordering::Relaxed) >= 60 {
        return;
    }
    let what = |r: (u64, u64)| {
        let mut v = Vec::new();
        if busy(&[r]) {
            v.push("written by GPU work or a CP write not done");
        }
        if super::homes::any_stale(&[r]) {
            v.push("a home's newer data");
        }
        if v.is_empty() { "free".to_string() } else { v.join(", ") }
    };
    crate::info!(
        "forward: copy into {dst:#x}+{bytes:#x} not forwarded: counts {:#x}+8 {}, source {:#x}+{:#x} {} (flip {})",
        inputs[0].0,
        what(inputs[0]),
        inputs[1].0,
        inputs[1].1,
        what(inputs[1]),
        super::FRAMES.load(Ordering::Relaxed)
    );
}

/// Starts forwarding `words` at `base` (written by the dispatch of `program`
/// just recorded, after its own writes were noted); returns the entry's id.
/// Copies forwarded by the engine allocator owning their destination's MiB
/// (`engine::owner`; 0: none known), with their words (status line): which
/// allocations hold the per-view blocks (front end 4's targets).
static BY_OWNER: [[AtomicU64; 2]; 256] = [const { [const { AtomicU64::new(0) }; 2] }; 256];

pub fn add(base: u64, words: Vec<u32>, program: u64, hash: u64, from: Inputs, how: &'static str, queue: &str) -> u64 {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let o = &BY_OWNER[crate::engine::owner(base) as usize];
    o[0].fetch_add(1, Ordering::Relaxed);
    o[1].fetch_add(words.len() as u64, Ordering::Relaxed);
    let n = words.len() as u64;
    let old: Arc<[u32]> = if super::cp::guest_readable(base, 4 * n) {
        let mut v = vec![0u32; n as usize];
        unsafe { read_words(base, &mut v) };
        v.into()
    } else {
        Arc::from(Vec::new())
    };
    if held() {
        return add_held(id, base, words, program, hash, from, how, queue, old);
    }
    let mut g = ENTRIES.write();
    let end = base + 4 * words.len() as u64;
    // An entry this copy replaces (same destination and length, not retired:
    // the GPU may not have run its copy yet): its words and its own earlier
    // ones remain what memory can hold before this copy runs.
    let earlier: Arc<[Arc<[u32]>]> = match g.iter().find(|e| e.base == base && e.words.len() as u64 == n) {
        Some(e) if super::tune::forward_earlier() => {
            let mut v: Vec<Arc<[u32]>> = e.earlier.iter().cloned().collect();
            v.push(e.words.clone());
            if v.len() > EARLIER_MAX {
                v.drain(..v.len() - EARLIER_MAX);
            }
            v.into()
        }
        // One this copy's own write ended a moment ago (`written`).
        _ if super::tune::forward_earlier() => {
            let mut r = RECENT.lock();
            match r.iter().position(|x| x.0 == base && x.1 as u64 == n) {
                Some(i) => r.remove(i).2,
                None => Arc::from(Vec::new()),
            }
        }
        _ => Arc::from(Vec::new()),
    };
    g.retain(|e| !(e.base < end && base < e.base + 4 * e.words.len() as u64));
    if g.len() >= MAX_ENTRIES {
        g.remove(0);
    }
    if trace_on(base, 4 * n) {
        trace_life(format_args!("entry {id} {base:#x}+{:#x} made by {queue}", 4 * n));
    }
    let words: Arc<[u32]> = words.into();
    let core = Arc::new((base, 4 * n, words.clone(), old.clone(), earlier.clone()));
    g.push(Entry { id, base, words, seq: 0, program, hash, from, old, earlier, how, queue: queue.into(), write_backs: super::homes::WRITE_BACKS.load(Ordering::Relaxed), flip: super::FRAMES.load(Ordering::Relaxed), core });
    COUNT.store(g.len(), Ordering::Release);
    note_span(&g);
    GEN.fetch_add(1, Ordering::AcqRel);
    STATS[0].fetch_add(1, Ordering::Relaxed);
    id
}

/// `add` on a thread with a held view: the entry is its own; its earlier
/// words come from the entry it replaces there, else from the global one
/// over the destination (hidden from it or not), else from `RECENT`.
#[allow(clippy::too_many_arguments)]
fn add_held(id: u64, base: u64, words: Vec<u32>, program: u64, hash: u64, from: Inputs, how: &'static str, queue: &str, old: Arc<[u32]>) -> u64 {
    let n = words.len() as u64;
    let end = base + 4 * n;
    let chain = |e: &Entry| -> Arc<[Arc<[u32]>]> {
        let mut v: Vec<Arc<[u32]>> = e.earlier.iter().cloned().collect();
        v.push(e.words.clone());
        if v.len() > EARLIER_MAX {
            v.drain(..v.len() - EARLIER_MAX);
        }
        v.into()
    };
    HELD.with(|h| {
        let mut h = h.borrow_mut();
        let x = h.as_mut().expect("held view");
        let earlier: Arc<[Arc<[u32]>]> = if !super::tune::forward_earlier() {
            Arc::from(Vec::new())
        } else if let Some(e) = x.entries.iter().find(|e| e.base == base && e.words.len() as u64 == n) {
            chain(e)
        } else if let Some(e) = ENTRIES.read().iter().find(|e| e.base == base && e.words.len() as u64 == n) {
            chain(e)
        } else {
            let mut r = RECENT.lock();
            match r.iter().position(|y| y.0 == base && y.1 as u64 == n) {
                Some(i) => r.remove(i).2,
                None => Arc::from(Vec::new()),
            }
        };
        x.entries.retain(|e| !(e.base < end && base < e.base + 4 * e.words.len() as u64));
        if x.entries.len() >= MAX_ENTRIES {
            x.entries.remove(0);
        }
        if trace_on(base, 4 * n) {
            trace_life(format_args!("entry {id} {base:#x}+{:#x} made by {queue} (held)", 4 * n));
        }
        let words: Arc<[u32]> = words.into();
        let core = Arc::new((base, 4 * n, words.clone(), old.clone(), earlier.clone()));
        x.entries.push(Entry { id, base, words, seq: 0, program, hash, from, old, earlier, how, queue: queue.into(), write_backs: super::homes::WRITE_BACKS.load(Ordering::Relaxed), flip: super::FRAMES.load(Ordering::Relaxed), core });
        x.version += 1;
    });
    STATS[0].fetch_add(1, Ordering::Relaxed);
    HELD_STATS[0].fetch_add(1, Ordering::Relaxed);
    id
}

/// Starts a check of a parallel worker's buffer update, or of a copy left a
/// dispatch on a queue whose copies are not forwarded (`fe2::check_copies`:
/// a stale source in the mirror shows as words still as before) (`Check`);
/// its id.
pub fn add_check(base: u64, words: Vec<u32>, what: &'static str, queue: &str) -> u64 {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let n = words.len() as u64;
    let old: Vec<u32> = if super::cp::guest_readable(base, 4 * n) { (0..n).map(|k| unsafe { std::ptr::read_volatile((base + 4 * k) as *const u32) }).collect() } else { Vec::new() };
    CHECK_STATS[0].fetch_add(1, Ordering::Relaxed);
    CHECK_STATS[1].fetch_add(n, Ordering::Relaxed);
    let mut g = CHECKS.lock();
    if g.len() >= MAX_CHECKS {
        let c = g.remove(0);
        check_untrack(&c);
    }
    for slot in check_pages(base, 4 * n) {
        slot.fetch_add(1, Ordering::AcqRel);
    }
    g.push(Check { id, base, words, old, seq: 0, what, queue: queue.into() });
    CHECK_COUNT.store(g.len(), Ordering::Release);
    id
}

/// Drops the entries of batches that were never submitted (what the
/// graphics command processor recorded past a label wait, dropped).
pub fn drop_entries(ids: &[u64]) {
    if ids.is_empty() || COUNT.load(Ordering::Acquire) == 0 {
        return;
    }
    let mut g = ENTRIES.write();
    let before = g.len();
    for e in g.iter().filter(|e| ids.contains(&e.id) && trace_on(e.base, 4 * e.words.len() as u64)) {
        trace_life(format_args!("entry {} {:#x} dropped (its batch was not submitted)", e.id, e.base));
    }
    g.retain(|e| !ids.contains(&e.id));
    if g.len() != before {
        COUNT.store(g.len(), Ordering::Release);
        note_span(&g);
        GEN.fetch_add(1, Ordering::AcqRel);
    }
}

/// Drops the checks of batches that were never submitted.
pub fn drop_checks(ids: &[u64]) {
    if ids.is_empty() || CHECK_COUNT.load(Ordering::Acquire) == 0 {
        return;
    }
    let mut g = CHECKS.lock();
    g.retain(|c| {
        let keep = !ids.contains(&c.id);
        if !keep {
            check_untrack(c);
        }
        keep
    });
    CHECK_COUNT.store(g.len(), Ordering::Release);
}

/// The batch holding these entries' copies was submitted as `seq`.
pub fn submitted(ids: &[u64], seq: u64) {
    if ids.is_empty() {
        return;
    }
    if CHECK_COUNT.load(Ordering::Acquire) != 0 {
        let mut g = CHECKS.lock();
        for c in g.iter_mut() {
            if c.seq == 0 && ids.contains(&c.id) {
                c.seq = seq;
            }
        }
    }
    let mut g = ENTRIES.write();
    for e in g.iter_mut() {
        if ids.contains(&e.id) {
            e.seq = seq;
            if trace_on(e.base, 4 * e.words.len() as u64) {
                trace_life(format_args!("entry {} {:#x} submitted in batch {seq}", e.id, e.base));
            }
        }
    }
}

/// Batches up to `done` completed: their entries' words are compared with
/// memory (the GPU copied them by now) and the entries end.
pub fn completed(done: u64) {
    if CHECK_COUNT.load(Ordering::Acquire) != 0 {
        complete_checks(done);
    }
    if COUNT.load(Ordering::Acquire) == 0 {
        return;
    }
    let due: Vec<Entry> = {
        let mut g = ENTRIES.write();
        if !g.iter().any(|e| e.seq != 0 && e.seq <= done) {
            return;
        }
        let (due, keep): (Vec<Entry>, Vec<Entry>) = std::mem::take(&mut *g).into_iter().partition(|e| e.seq != 0 && e.seq <= done);
        for e in due.iter().filter(|e| trace_on(e.base, 4 * e.words.len() as u64)) {
            trace_life(format_args!("entry {} {:#x} retired (batch {} done, {done} completed)", e.id, e.base, e.seq));
        }
        *g = keep;
        COUNT.store(g.len(), Ordering::Release);
        note_span(&g);
        GEN.fetch_add(1, Ordering::AcqRel);
        due
    };
    for e in due {
        STATS[2].fetch_add(1, Ordering::Relaxed);
        if !super::cp::guest_readable(e.base, 4 * e.words.len() as u64) {
            continue;
        }
        // A destination in a video-memory home: the copy wrote the home,
        // and guest memory holds the old words until a reader on the CPU side
        // has the home written back (`homes`): nothing to compare here (these
        // were all the "did not land" reports of 5-2 loads, FINDINGS.md
        // 2026-10-16).
        if super::homes::overlaps(e.base, 4 * e.words.len() as u64) {
            STATS[10].fetch_add(1, Ordering::Relaxed);
            continue;
        }
        let mut differ = 0u64;
        let mut rewritten = 0u64;
        let mut first = None;
        for (k, &w) in e.words.iter().enumerate() {
            let now = unsafe { std::ptr::read_volatile((e.base + 4 * k as u64) as *const u32) };
            if now == w {
                continue;
            }
            if e.old.get(k) == Some(&now) && e.old[k] != w {
                differ += 1;
                first.get_or_insert((k, w, now));
            } else {
                rewritten += 1;
            }
        }
        STATS[9].fetch_add(rewritten, Ordering::Relaxed);
        STATS[5].fetch_add(e.words.len() as u64 - differ - rewritten, Ordering::Relaxed);
        if let Some((k, w, now)) = first {
            STATS[6].fetch_add(differ, Ordering::Relaxed);
            // What changed since the copy was recorded: its source, its
            // control block, or neither (then something else wrote the
            // destination, or the GPU copied other words).
            let f = &e.from;
            let src_now: Vec<u32> = if super::cp::guest_readable(f.src, (f.src_words.len() as u64).saturating_sub(1) * f.stride + 4) {
                (0..f.src_words.len() as u64).map(|j| unsafe { std::ptr::read_volatile((f.src + j * f.stride) as *const u32) }).collect()
            } else {
                Vec::new()
            };
            let src_changed = src_now.iter().zip(&f.src_words).filter(|(a, b)| a != b).count();
            let cb_now = if super::cp::guest_readable(f.cb, 8) { unsafe { [std::ptr::read_volatile(f.cb as *const u32), std::ptr::read_volatile((f.cb + 4) as *const u32)] } } else { [0, 0] };
            // A few words (at most 2, or 1 in 512) as before, or any number
            // with the copy's source and control block as when it was
            // recorded: memory missed them, not the forwarded result (the GPU
            // copied what the readers were given; a write of the previous
            // frame's block over the copy's in the two Doran boots of
            // 2026-11-06, 4 words of the per-view block and a whole 110-word
            // copy in three boots of 2026-11-07): the destination stays
            // forwarded, its readers taking the words the copy computes
            // rather than memory's (refusing it never mended memory and
            // slowed those boots 5-20% for good). A destination missing words
            // with unchanged inputs a fourth time within MISS_WINDOW flips is
            // refused (a copy the forwarding computed wrongly would miss at
            // every frame; such misses came about once a boot-hour, the
            // mirror then holding the title's later words, 2026-11-07, so a
            // count for the whole session would refuse a long session's block
            // in the end). Logged and counted (`TOLERATED`).
            let few = differ <= 2.max(e.words.len() as u64 / 512);
            let same_inputs = !src_now.is_empty() && src_changed == 0 && cb_now[0] as u64 == f.count && cb_now[1] as u64 == f.modulus;
            let misses = if few || !same_inputs {
                0
            } else {
                let flip = super::FRAMES.load(Ordering::Relaxed);
                let mut g = MISSES.lock();
                let c = g.get_or_insert_with(HashMap::new).entry((e.hash, e.base)).or_insert((0, flip));
                // (A window of MISS_WINDOW flips from its first miss.)
                if flip.saturating_sub(c.1) > MISS_WINDOW {
                    *c = (0, flip);
                }
                c.0 += 1;
                c.0
            };
            let keep = few || (same_inputs && misses <= 3);
            if keep {
                TOLERATED[0].fetch_add(1, Ordering::Relaxed);
                TOLERATED[1].fetch_add(differ, Ordering::Relaxed);
            }
            static LOGGED: AtomicU64 = AtomicU64::new(0);
            if LOGGED.fetch_add(1, Ordering::Relaxed) < 20 {
                crate::warn!(
                    "gpu: forwarded copy to {:#x} (cs {:#x}, batch {}): {differ} of {} words still as before the copy after it ran, first dword {k}: forwarded {w:#x}, memory {now:#x}; source {:#x} ({} words, stride {}): {src_changed} words changed since recorded{}; control block {:#x}: count {} modulus {} when recorded, {} {} now; last CP write to the source: {}; destination bound {} by {}, in a home now: {}, home write-backs since: {}; {}",
                    e.base,
                    e.program,
                    e.seq,
                    e.words.len(),
                    f.src,
                    f.src_words.len(),
                    f.stride,
                    if src_now.is_empty() { " (unreadable now)" } else { "" },
                    f.cb,
                    f.count,
                    f.modulus,
                    cb_now[0],
                    cb_now[1],
                    super::cp::last_write_info(f.src).unwrap_or_else(|| "none".into()),
                    e.how,
                    e.queue,
                    super::homes::overlaps(e.base, 4 * e.words.len() as u64),
                    super::homes::WRITE_BACKS.load(Ordering::Relaxed).saturating_sub(e.write_backs),
                    if few {
                        "the destination stays forwarded (a few words)".to_string()
                    } else if keep {
                        format!("the destination stays forwarded (its inputs as recorded: memory missed the copy's words; {misses} of 3 such within {MISS_WINDOW} flips tolerated)")
                    } else {
                        "this destination is no longer forwarded".to_string()
                    }
                );
                crate::warn!("gpu: the recent copies over {:#x} (recorded at flip {}, now {}): {}", e.base, e.flip, super::FRAMES.load(Ordering::Relaxed), copies_over(e.base, 4 * e.words.len() as u64));
                // (Whether the title unmapped the destination since: GPU
                // writes into a window imported before would not reach the
                // memory mapped there now.)
                let unmaps = crate::mem::unmaps_covering(e.base);
                crate::warn!("gpu: unmaps covering {:#x}: {}", e.base, if unmaps.is_empty() { "none noted".to_string() } else { unmaps.join("; ") });
                // The same words in the mirror (where the GPU's copy wrote
                // them): the copy's there means the write-back lost them,
                // the old ones that the copy never wrote there (later copies
                // into the block may have written it since). Read on a thread
                // of its own: the completion thread must not wait for the GPU
                // (batches may wait for its signals).
                let a = (e.base + 4 * k as u64) & !15;
                let first = ((a - e.base) / 4) as usize;
                let copied: Vec<u32> = e.words.iter().skip(first).take(4).copied().collect();
                let before: Vec<u32> = e.old.iter().skip(first).take(4).copied().collect();
                if (super::resident::MIRROR_BASE..super::resident::MIRROR_END).contains(&a) {
                    let _ = std::thread::Builder::new().name("forward-check".into()).spawn(move || {
                        let hex = |v: &[u32]| v.iter().map(|w| format!("{w:#x}")).collect::<Vec<_>>().join(" ");
                        match super::resident::readback_now(a, 16) {
                            Ok(b) => {
                                let m: Vec<u32> = b.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
                                crate::warn!("gpu: the mirror at {a:#x} after the copy that did not land: {} (the copy's {}, before it {})", hex(&m), hex(&copied), hex(&before));
                                // Where the write-back would have stored them.
                                crate::warn!("gpu: imports at the copy that did not land: {}", super::exec::import_diag(a));
                            }
                            Err(err) => crate::warn!("gpu: the mirror at {a:#x} not read back: {err}"),
                        }
                    });
                }
            }
            if !keep {
                DISTRUSTED.lock().get_or_insert_with(HashSet::new).insert((e.hash, e.base));
            }
        }
    }
}

/// Copies whose words still as before after they ran (a few, or with their
/// inputs unchanged) kept their destination forwarded: [copies, words].
static TOLERATED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// (program hash, destination) pairs: copies whose words memory missed with
/// their inputs unchanged, and the flip their window began (the fourth within
/// MISS_WINDOW flips refuses the destination).
static MISSES: Mutex<Option<HashMap<(u64, u64), (u32, u64)>>> = Mutex::new(None);

/// Flips over which a destination's misses with unchanged inputs are counted
/// (~1-2 minutes of play).
const MISS_WINDOW: u64 = 3600;

/// Batches up to `done` completed: their workers' buffer updates are
/// compared with memory.
fn complete_checks(done: u64) {
    let due: Vec<Check> = {
        let mut g = CHECKS.lock();
        if !g.iter().any(|c| c.seq != 0 && c.seq <= done) {
            return;
        }
        let (due, keep): (Vec<Check>, Vec<Check>) = std::mem::take(&mut *g).into_iter().partition(|c| c.seq != 0 && c.seq <= done);
        *g = keep;
        for c in &due {
            check_untrack(c);
        }
        CHECK_COUNT.store(g.len(), Ordering::Release);
        due
    };
    for c in due {
        if !super::cp::guest_readable(c.base, 4 * c.words.len() as u64) {
            continue;
        }
        let (mut equal, mut stale, mut other) = (0u64, 0u64, 0u64);
        for (k, &w) in c.words.iter().enumerate() {
            let now = unsafe { std::ptr::read_volatile((c.base + 4 * k as u64) as *const u32) };
            if now == w {
                equal += 1;
            } else if c.old.get(k) == Some(&now) {
                stale += 1;
            } else {
                other += 1;
            }
        }
        CHECK_STATS[2].fetch_add(equal, Ordering::Relaxed);
        CHECK_STATS[3].fetch_add(stale, Ordering::Relaxed);
        CHECK_STATS[4].fetch_add(other, Ordering::Relaxed);
        if stale > 0 {
            static LOGGED: AtomicU64 = AtomicU64::new(0);
            if LOGGED.fetch_add(1, Ordering::Relaxed) < 20 {
                crate::warn!("gpu: {} to {:#x} ({}, batch {}): {stale} of {} words still as before it after it ran", c.what, c.base, c.queue, c.seq, c.words.len());
            }
        }
    }
}

/// Census (`DS_HS_CENSUS`): [entries ended by a write covering part of them, the words they
/// kept outside it, entries ended by a write covering all of them] (`written`).
static PARTIAL_ENDS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// The status line ("" when nothing was forwarded).
pub fn status_line() -> String {
    let s: Vec<u64> = STATS.iter().map(|c| c.load(Ordering::Relaxed)).collect();
    if s[0] == 0 && s[7] == 0 {
        return String::new();
    }
    let names: std::collections::HashMap<u8, String> = crate::engine::allocators().into_iter().map(|a| (a.id, a.name)).collect();
    let mut owners: Vec<(u8, u64, u64)> = (0..256usize).map(|i| (i as u8, BY_OWNER[i][0].load(Ordering::Relaxed), BY_OWNER[i][1].load(Ordering::Relaxed))).filter(|x| x.1 > 0).collect();
    owners.sort_by(|a, b| b.1.cmp(&a.1));
    let owners: Vec<String> = owners.iter().take(6).map(|&(i, n, w)| format!("{} {n} ({w} words)", names.get(&i).cloned().unwrap_or_else(|| format!("owner {i}")))).collect();
    let k: Vec<u64> = CHECK_STATS.iter().map(|c| c.load(Ordering::Relaxed)).collect();
    let partial = if super::hscensus::on() { format!("    forwarded entries ended by later writes (`DS_HS_CENSUS`): {} covered in part ({} words of theirs outside the write dropped), {} covered whole
", PARTIAL_ENDS[0].load(Ordering::Relaxed), PARTIAL_ENDS[1].load(Ordering::Relaxed), PARTIAL_ENDS[2].load(Ordering::Relaxed)) } else { String::new() };
    partial + &format!(
        "    forwarded copies: {} made ({} not: inputs still written or odd shapes), {} ended by later writes, {} by the title's rewrites, {} retired after their batch ({} into a video-memory home, not compared); {} words served, {} stage reads with no wait for the copy; after the copies ran {} words equal, {} as before the copy (it did not land; {} copies of a few such words or unchanged inputs kept forwarded, {} words), {} rewritten since; checked after their batches {} ({} words; {} words equal, {} as before, {} rewritten; {} checks ended by later writes); past parallel runs {} (published {}, dropped {}); destinations by engine allocator: {}\n",
        s[0], s[7], s[1], s[8], s[2], s[10], s[3], s[4], s[5], s[6],
        TOLERATED[0].load(Ordering::Relaxed),
        TOLERATED[1].load(Ordering::Relaxed),
        s[9], k[0], k[1], k[2], k[3], k[4], k[5],
        HELD_STATS[0].load(Ordering::Relaxed),
        HELD_STATS[1].load(Ordering::Relaxed),
        HELD_STATS[2].load(Ordering::Relaxed),
        owners.join(", ")
    ) + &if super::tune::forward_compute() {
        format!(
            "    compute queues' waits for copies already landed (`tune forward_compute`): {} of {} checked left out\n",
            LANDED[0].load(Ordering::Relaxed),
            LANDED[1].load(Ordering::Relaxed)
        )
    } else {
        String::new()
    } + &if skip_on() {
        format!(
            "    copy kernels left out with their words already in memory (`DS_COPY_SKIP=1`): {} checked, {} left out, {} not computed (inputs still written or odd shapes), {} with their destination still to be written, {} with other words\n",
            SKIP[0].load(Ordering::Relaxed),
            SKIP[1].load(Ordering::Relaxed),
            SKIP[2].load(Ordering::Relaxed),
            SKIP[3].load(Ordering::Relaxed),
            SKIP[4].load(Ordering::Relaxed)
        )
    } else {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs() -> Inputs {
        Inputs { src: 0, stride: 0, src_words: Vec::new(), cb: 0, count: 0, modulus: 0 }
    }

    /// Readers on two threads take the words of the generation they read in, from one shared
    /// copy, and a change made between their reads shows on both (`with_local_span`).
    #[test]
    fn threads_read_each_generation() {
        // (The copy shared by the threads, as on AMD Linux; read once, so before any reader.)
        SHARED_DEFAULT.store(true, Ordering::Relaxed);
        if !super::super::tune::forward_earlier() {
            return;
        }
        // (Below guest memory: no old words are read, so a reader's word is known as one an
        // earlier copy into the destination left.)
        let (a, b) = (0x4000_0000u64, 0x4000_1000u64);
        enable_here();
        add(a, vec![9; 4], 0, 0, inputs(), "test", "q");
        add(a, vec![1, 2, 3, 4], 0, 0, inputs(), "test", "q");
        let mut out = [9u32; 4];
        overlay(a, &mut out);
        assert_eq!(out, [1, 2, 3, 4]);
        let other = |base: u64, fill: u32| {
            std::thread::spawn(move || {
                enable_here();
                let mut out = [fill; 6];
                overlay(base, &mut out);
                out
            })
            .join()
            .unwrap()
        };
        assert_eq!(other(a, 9), [1, 2, 3, 4, 9, 9]);
        add(b, vec![7; 2], 0, 0, inputs(), "test", "q");
        add(b, vec![5, 6], 0, 0, inputs(), "test", "q");
        assert_eq!(other(b, 7), [5, 6, 7, 7, 7, 7]);
        let mut out = [7u32; 2];
        overlay(b, &mut out);
        assert_eq!(out, [5, 6]);
        // A write over the first destination ends its entry for both.
        written(a, 16);
        let mut out = [9u32; 4];
        overlay(a, &mut out);
        assert_eq!(out, [9; 4]);
        assert_eq!(other(a, 9), [9; 6]);
    }
}
