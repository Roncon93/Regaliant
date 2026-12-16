//! The display's refreshes on Linux. The compositor's vblank clock is not exposed to a client
//! here; with `DS_LINUX_VBLANK_CLOCK=1` (off by default; 2, the default with AMD graphics, `linux_main::LINUX_AMD_DEFAULTS`: only while Detail Distance Short fades distant models out, `pacing`) the presents' own completions stand in for it:
//! each present's id is waited for (VK_KHR_present_wait, `present::present_waiter`) and the times
//! the frames were shown, every refresh or every few, are fitted to a grid of the display's
//! period (`snapshot`). The vblank thread then ticks just after each refresh (`lock`,
//! `videoout`): on a 120 Hz screen flips two refreshes apart, each presented right after the
//! refresh before the one that shows it.
//!
//! Why: on the vblank thread's free-running 59.94 Hz timer the flips drift against a 119.998 Hz
//! TV by a refresh every ~9 s, and for a second or two each time the presents land within a
//! fraction of a millisecond of the compositor's latch: frames go 3 and 1 refreshes, 1-1.5% of
//! them, an on-screen 1% low of 40 fps under a present-call 1% low of 55-58 (pst1-1 and pst0-1,
//! the Steam machine's walk at fade 200, 2026-12-10). There the shown times sat within ~0.15 ms
//! of their fitted grid (a few woken later), and a present made later than ~0.05 ms before a
//! grid point was shown a refresh after it.
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::time::{Duration, Instant};
#[derive(Clone, Copy, Debug)]
pub struct Snap {
    /// When the last vblank came and its number.
    pub last: Instant,
    pub count: u64,
    /// The refresh period measured over the last second (up to 128 vblanks).
    pub period: Duration,
    /// The mode's refresh rate (Hz, as Windows gives it: whole numbers).
    pub mode_hz: u32,
}

/// `DS_LINUX_VBLANK_CLOCK`: 1 the presents' shown times pace the title's vblank always; 2 only
/// while distant models fade out sooner (Detail Distance Short, `pcsettings::model_fade_on`):
/// without the fade the palace valley's ~17.2 ms frames miss refreshes either way, and waiting
/// for the next refresh then lowered the walk's fps (59.2 vs 59.45, nf1/nf0, 2026-12-10); else 0.
fn mode() -> u8 {
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| {
        let m = match std::env::var("DS_LINUX_VBLANK_CLOCK").ok().as_deref().map(str::trim) {
            Some("1") => 1,
            Some("2") => 2,
            _ => 0,
        };
        if m != 0 {
            crate::info!(
                "display clock: the presents' shown times (present waits) fitted to the display's refreshes; the title's vblank ticks just after each{} (DS_LINUX_VBLANK_CLOCK={m})",
                if m == 2 { " while distant models fade out sooner (Detail Distance Short)" } else { "" }
            );
        }
        m
    })
}

/// Whether the presents' shown times are kept (`DS_LINUX_VBLANK_CLOCK` 1 or 2; the present
/// waits run then).
pub fn enabled() -> bool {
    mode() != 0
}

/// Whether they pace the title's vblank now (`mode`).
pub fn pacing() -> bool {
    match mode() {
        1 => true,
        2 => crate::pcsettings::model_fade_on(),
        _ => false,
    }
}

/// The last shown times (up to 128, the last two seconds).
static SHOWN: Mutex<VecDeque<Instant>> = Mutex::new(VecDeque::new());
/// The fit as last made: for the samples up to this one (their newest and count), the grid
/// point of the newest and the period in seconds.
static FIT: Mutex<Option<(Instant, usize, Instant, f64)>> = Mutex::new(None);
/// The grid's last refresh as last numbered (`snapshot`): its time and number, so the numbers
/// stay one apart a refresh as the fit moves.
static NUMBERED: Mutex<Option<(Instant, u64)>> = Mutex::new(None);

/// A present shown at `t` (its present wait returned then).
pub fn note_shown(t: Instant) {
    if !enabled() {
        return;
    }
    let mut s = SHOWN.lock();
    s.push_back(t);
    while s.len() > 128 || s.front().is_some_and(|&f| t.saturating_duration_since(f) > Duration::from_secs(2)) {
        s.pop_front();
    }
}

/// The display's grid from the shown times: the grid point of the newest and the period
/// (seconds). None with under 24 of them, under half a second of them, or none in the last
/// quarter second (no presents: the grid would be a guess), or a period 2% off the mode's.
fn fit(now: Instant) -> Option<(Instant, f64)> {
    let s = SHOWN.lock();
    let (&first, &newest) = (s.front()?, s.back()?);
    if s.len() < 24 || now.saturating_duration_since(newest) > Duration::from_millis(250) || newest.duration_since(first) < Duration::from_millis(500) {
        return None;
    }
    {
        let f = FIT.lock();
        if let Some((n, len, at, p)) = *f {
            if n == newest && len == s.len() {
                return Some((at, p));
            }
        }
    }
    let p0 = 1.0 / nominal_refresh().clamp(24.0, 500.0);
    // (Each shown time numbered by the mode's period from the first: two seconds at 0.1% off
    // stay well inside half a refresh.)
    let pts: Vec<(f64, f64)> = s
        .iter()
        .map(|&t| {
            let dt = t.duration_since(first).as_secs_f64();
            ((dt / p0).round(), dt)
        })
        .collect();
    drop(s);
    // The period by least squares, then again without the times woken a millisecond or more
    // off the median (a present wait woken late); the phase is the median's.
    let solve = |pts: &[(f64, f64)]| -> Option<(f64, f64)> {
        let n = pts.len() as f64;
        if n < 12.0 {
            return None;
        }
        let mk = pts.iter().map(|x| x.0).sum::<f64>() / n;
        let mt = pts.iter().map(|x| x.1).sum::<f64>() / n;
        let sxx = pts.iter().map(|x| (x.0 - mk).powi(2)).sum::<f64>();
        if sxx <= 0.0 {
            return None;
        }
        let p = pts.iter().map(|x| (x.0 - mk) * (x.1 - mt)).sum::<f64>() / sxx;
        let mut r: Vec<f64> = pts.iter().map(|x| x.1 - x.0 * p).collect();
        r.sort_by(|a, b| a.total_cmp(b));
        Some((p, r[r.len() / 2]))
    };
    let (p, phase) = solve(&pts)?;
    let inliers: Vec<(f64, f64)> = pts.iter().copied().filter(|x| (x.1 - x.0 * p - phase).abs() < 1e-3).collect();
    let (p, phase) = solve(&inliers).unwrap_or((p, phase));
    if !(p > 0.0) || (p / p0 - 1.0).abs() > 0.02 {
        return None;
    }
    let at = first + Duration::from_secs_f64((phase + pts.last()?.0 * p).max(0.0));
    *FIT.lock() = Some((newest, pts.len(), at, p));
    Some((at, p))
}

pub fn start() {}
pub fn snapshot() -> Option<Snap> {
    if !pacing() {
        return None;
    }
    grid()
}
/// The grid itself, whether or not it paces the title's vblank (frame generation's presents
/// follow it whenever the shown times are kept, `framegen::adaptive`).
pub fn grid() -> Option<Snap> {
    if !enabled() {
        return None;
    }
    let now = Instant::now();
    let (at, p) = fit(now)?;
    // The grid's last refresh at or before now (the fit's point is the newest shown time's,
    // at most a quarter second back), numbered on from the last one numbered.
    let k = (now.saturating_duration_since(at).as_secs_f64() / p).floor();
    let last = at + Duration::from_secs_f64(k * p);
    let mut n = NUMBERED.lock();
    let count = match *n {
        Some((t, c)) => {
            let d = if last >= t { (last - t).as_secs_f64() / p } else { -((t - last).as_secs_f64() / p) };
            (c as i64 + d.round() as i64).max(c as i64) as u64
        }
        None => 1,
    };
    *n = Some((last, count));
    Some(Snap { last, count, period: Duration::from_secs_f64(p), mode_hz: nominal_refresh().round() as u32 })
}
pub fn lock() -> Option<Snap> {
    snapshot()
}
pub fn forced_refreshes() -> Option<u32> {
    None
}
/// Windows' mix of two whole refresh counts a frame on fast fixed-refresh screens (0.2.1, GitHub
/// issue 60): Linux paces by its own vblank clock, so a whole number always.
pub fn mixed_refreshes(_display_hz: f64, _limit_fps: f64) -> Option<f64> {
    None
}
pub fn vrr_seen() -> bool {
    false
}
pub fn refreshes_for(hz: f64, fps: f64) -> u32 {
    (hz / fps.max(1.0)).round().max(1.0) as u32
}
pub fn sim_hz() -> Option<f64> {
    None
}
pub fn reset_cadence() {}
pub fn note_present() {}
pub fn window_clause() -> String {
    String::new()
}
pub fn status_line() -> String {
    if !enabled() {
        return "Linux compositor vblank clock unavailable".into();
    }
    if !pacing() {
        return "Linux display clock (presents' shown times): kept, not pacing (no model fade-out: DS_LINUX_VBLANK_CLOCK=2)".into();
    }
    match snapshot() {
        Some(s) => format!("Linux display clock (presents' shown times): {:.3} Hz, locked {} time(s)", 1.0 / s.period.as_secs_f64(), LOCKS.load(std::sync::atomic::Ordering::Relaxed)),
        None => "Linux display clock (presents' shown times): no grid yet".into(),
    }
}

pub static LOCKS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
pub static FLIPS_APART: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// A free-running software grid is not the compositor's refresh clock. Keep it only
/// for diagnosis; otherwise use videoout's existing ready-frame/cap-deadline path
/// (or the presents' shown times, `enabled`).
pub fn timer_grid() -> bool {
    static GRID: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *GRID.get_or_init(|| std::env::var("DS_LINUX_VBLANK_GRID").ok().as_deref() == Some("1"))
}
pub static MODE_MILLIHZ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(60000);
pub fn nominal_refresh() -> f64 { MODE_MILLIHZ.load(std::sync::atomic::Ordering::Relaxed) as f64 / 1000.0 }
