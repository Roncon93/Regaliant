//! Windows sampled-thread diagnostics are not available; no fabricated samples.
pub fn start() {}
pub fn reset() {}
pub fn report() -> String {
    "guest profiler unavailable on Linux".into()
}
pub fn start_trace() {}
pub fn explain(_lo: u64, _hi: u64) -> Option<String> {
    None
}
pub fn explain_cp(_lo: u64, _hi: u64) -> Option<String> {
    None
}
pub fn explain_par(_lo: u64, _hi: u64) -> Option<String> {
    None
}
pub fn explain_submit(_lo: u64, _hi: u64) -> Option<String> {
    None
}
/// (Upstream's frame-thread note for the guest profiler's trace, which Linux does not record.)
pub fn note_frame_thread() {}
pub fn explain_busy(_lo: u64, _hi: u64) -> Option<String> {
    None
}
pub fn explain_reads(_lo: u64, _hi: u64) -> Option<String> {
    None
}
/// A host thread's name (`/proc/self/task/<tid>/comm`), empty when it has ended.
pub(crate) fn thread_description(tid: u32) -> String {
    std::fs::read_to_string(format!("/proc/self/task/{tid}/comm")).map(|s| s.trim().to_string()).unwrap_or_default()
}
