//! Guest memory kept still while the driver takes it (`imports::worker`): Linux's pass-through.
//!
//! On Windows an import checks each page for the GPU's writes by reading its first byte and
//! writing it back, so a store another thread makes in between is undone, and the title's threads
//! are suspended for it (the Windows file). Linux pins the pages without writing them: nothing a
//! thread stores is undone, so imports go on beside the title's stores, as before 0.2.3. Same
//! interface as the Windows file.
use parking_lot::{RwLock, RwLockReadGuard};

static STORES: RwLock<()> = RwLock::new(());

/// A file read into guest [base, base + len) (`mem::kernel_io`): nothing to hold off on Linux.
pub struct IoGuard;
pub fn io(_base: u64, _len: u64) -> IoGuard {
    IoGuard
}

/// Held around a store of ours into guest memory on a thread that is not the title's (no import
/// ever waits for it on Linux).
pub fn store() -> RwLockReadGuard<'static, ()> {
    STORES.read()
}

/// Runs `make`, an import of guest [lo, hi): at once on Linux.
pub fn import<T>(_lo: u64, _hi: u64, _touch: bool, make: impl FnOnce() -> T) -> Option<T> {
    Some(make())
}

/// The gate's line for the alone mode's log.
pub fn status() -> String {
    "not needed on Linux (pages are pinned without being written)".into()
}
