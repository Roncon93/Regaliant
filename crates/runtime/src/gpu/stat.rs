//! Statistics counters the recording threads all add to (`Sharded`).
use std::cell::Cell;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Shards owned by one thread each (the first threads to add to any counter), then shards the
/// later threads share.
const OWNED: usize = 56;
const SHARED: usize = 8;
const SHARDS: usize = OWNED + SHARED;

/// A statistics counter in shards of a cache line each pair: a thread adds to its own shard
/// (`fetch_add`), a reader sums them (`load`). Counters the graphics command processor and its
/// parallel workers all bumped per draw kept one cache line moving between their cores: the
/// lines doing so were ~1.5% of the graphics CP's samples at a Boletarian Palace save (P78,
/// 2026-12-02), `INDEX_SNAPS` alone 0.7%. As `AtomicU64` for these uses, except that an
/// addition returns nothing (a shard's old value is not the counter's).
///
/// The first `OWNED` threads own a shard each and add to it with a plain load and store (no
/// locked instruction; only its thread writes it). Until P89 the threads took 16 shards in turn
/// with locked additions: the graphics CP shared its shard with a later thread, and the two
/// per-draw additions of `INDEX_SNAPS` / `INDEX_SNAP_BYTES` were still ~0.7% of its samples
/// (2026-12-02 evening).
pub struct Sharded([Shard; SHARDS]);

/// (128 bytes: a cache line and the one the adjacent-line prefetcher pairs with it.)
#[repr(align(128))]
struct Shard(AtomicU64);

static NEXT: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    /// This thread's shard (usize::MAX: not taken yet).
    static MINE: Cell<usize> = const { Cell::new(usize::MAX) };
}

#[cold]
fn take_shard() -> usize {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let k = if n < OWNED { n } else { OWNED + n % SHARED };
    MINE.with(|m| m.set(k));
    k
}

impl Sharded {
    pub const fn new() -> Sharded {
        Sharded([const { Shard(AtomicU64::new(0)) }; SHARDS])
    }

    /// Adds `v` (the ordering is the shard's own; statistics ask for relaxed).
    #[inline]
    pub fn fetch_add(&self, v: u64, order: Ordering) {
        let k = match MINE.with(|m| m.get()) {
            usize::MAX => take_shard(),
            k => k,
        };
        let s = &self.0[k].0;
        if k < OWNED {
            // (Only this thread writes its own shard: readers see either value.)
            s.store(s.load(Ordering::Relaxed).wrapping_add(v), order_store(order));
        } else {
            s.fetch_add(v, order);
        }
    }

    /// The sum of the shards (each as of its own read).
    pub fn load(&self, order: Ordering) -> u64 {
        self.0.iter().map(|s| s.0.load(order)).fold(0, u64::wrapping_add)
    }
}

/// A store's ordering for an addition's (`Acquire` / `AcqRel` have no store form).
#[inline]
fn order_store(o: Ordering) -> Ordering {
    match o {
        Ordering::Release | Ordering::AcqRel | Ordering::SeqCst => Ordering::Release,
        _ => Ordering::Relaxed,
    }
}

impl Default for Sharded {
    fn default() -> Sharded {
        Sharded::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn threads_add_to_one_sum() {
        static C: Sharded = Sharded::new();
        // (More threads than owned shards: the later ones share.)
        let hs: Vec<_> = (0..80).map(|_| std::thread::spawn(|| (0..1000).for_each(|_| C.fetch_add(2, Ordering::Relaxed)))).collect();
        hs.into_iter().for_each(|h| h.join().unwrap());
        assert_eq!(C.load(Ordering::Relaxed), 160_000);
    }
}
