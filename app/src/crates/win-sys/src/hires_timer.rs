//! Drift-compensated sub-millisecond hardware pacing via Windows
//! `QueryPerformanceCounter` (QPC), `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`,
//! and a bounded `< 50 µs` `YieldProcessor` / `spin_loop` tail.
//!
//! Unlike `std::thread::sleep` (which drifts with Windows' scheduler tick and
//! accumulates per-round wake error), [`PhaseLockedPacer`] computes every
//! deadline strictly from the initial epoch (`epoch_ns + tick * period_ns`)
//! using exact integer rational arithmetic (`u128`), achieving zero cumulative
//! clock drift over multi-hour streaming sessions.

use std::io;
use std::sync::OnceLock;

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CREATE_WAITABLE_TIMER_MANUAL_RESET, CreateWaitableTimerExW,
    SetWaitableTimerEx, TIMER_ALL_ACCESS, WaitForSingleObject,
};
use windows::core::PCWSTR;

/// Spin-tail window before the exact QPC deadline (`45 µs < 50 µs`).
/// The OS high-resolution waitable timer sleeps until `deadline - SPIN_TAIL_NS`,
/// after which a brief `spin_loop()` (`PAUSE` / `YieldProcessor`) hits the exact
/// QPC tick without burning CPU during the bulk of the interval.
pub const SPIN_TAIL_NS: u64 = 45_000;

/// Monotonic hardware clock abstraction (real QPC in production; deterministic
/// virtual clock in accelerated multi-hour drift tests).
pub trait PacingClock {
    /// Current monotonic timestamp in nanoseconds.
    fn now_ns(&self) -> u64;

    /// Sleeps (coarse/high-res OS wait) until approximately `target_ns - SPIN_TAIL_NS`,
    /// then spins until `now_ns() >= target_ns`.
    fn wait_until_ns(&mut self, target_ns: u64);
}

/// Windows hardware `QueryPerformanceCounter` monotonic clock.
#[derive(Debug, Clone, Copy)]
pub struct QpcClock {
    freq: u64,
}

impl QpcClock {
    /// Reads `QueryPerformanceFrequency` once (cached process-wide).
    pub fn new() -> Self {
        static FREQ: OnceLock<u64> = OnceLock::new();
        let freq = *FREQ.get_or_init(|| {
            let mut f = 0i64;
            // SAFETY: `&mut f` is a valid aligned out-pointer; QPC is guaranteed
            // available on Windows XP and later.
            let _ = unsafe { QueryPerformanceFrequency(&mut f) };
            (f.max(1)) as u64
        });
        Self { freq }
    }

    /// Hardware counter frequency in ticks per second (typically 10 MHz on Windows 10/11).
    pub fn frequency_hz(&self) -> u64 {
        self.freq
    }

    /// Raw QPC counter reading in ticks.
    #[inline]
    pub fn raw_ticks(&self) -> u64 {
        let mut c = 0i64;
        // SAFETY: `&mut c` is a valid aligned out-pointer.
        let _ = unsafe { QueryPerformanceCounter(&mut c) };
        c.max(0) as u64
    }

    /// Monotonic time in nanoseconds converted with full `u128` precision.
    #[inline]
    pub fn now_ns(&self) -> u64 {
        let ticks = u128::from(self.raw_ticks());
        let freq = u128::from(self.freq);
        ((ticks * 1_000_000_000u128) / freq) as u64
    }
}

impl Default for QpcClock {
    fn default() -> Self {
        Self::new()
    }
}

/// Safe RAII wrapper around a Windows `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`
/// kernel timer handle paired with [`QpcClock`].
pub struct HighResTimer {
    handle: HANDLE,
    high_res: bool,
    clock: QpcClock,
}

// SAFETY: A Win32 waitable timer HANDLE is not thread-affine; only one owner
// mutably accesses `HighResTimer` at a time (`&mut self`).
unsafe impl Send for HighResTimer {}

impl HighResTimer {
    /// Creates a `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION` waitable timer, falling
    /// back cleanly to a standard manual-reset waitable timer if an older OS
    /// build declines the high-resolution flag.
    pub fn new() -> io::Result<Self> {
        let clock = QpcClock::new();
        // SAFETY: Null security attributes and null name create an anonymous
        // waitable timer; returned HANDLE is checked and owned by `Self`.
        let hi = unsafe {
            CreateWaitableTimerExW(
                None,
                PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION | CREATE_WAITABLE_TIMER_MANUAL_RESET,
                TIMER_ALL_ACCESS.0,
            )
        };
        if let Ok(handle) = hi
            && !handle.is_invalid()
        {
            return Ok(Self { handle, high_res: true, clock });
        }
        // Fallback for pre-1803 Windows builds
        // SAFETY: Same anonymous waitable timer creation with standard flag.
        let std_handle = unsafe {
            CreateWaitableTimerExW(None, PCWSTR::null(), CREATE_WAITABLE_TIMER_MANUAL_RESET, TIMER_ALL_ACCESS.0)
        }
        .map_err(io::Error::other)?;
        if std_handle.is_invalid() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { handle: std_handle, high_res: false, clock })
    }

    /// True if `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION` was accepted by the kernel.
    pub fn is_high_resolution(&self) -> bool {
        self.high_res
    }

    /// Accesses the underlying [`QpcClock`].
    pub fn clock(&self) -> QpcClock {
        self.clock
    }

    /// Sleeps via the kernel waitable timer for `duration_ns` nanoseconds (relative,
    /// 100 ns kernel units). Returns early if `duration_ns < 100`.
    pub fn sleep_kernel_ns(&mut self, duration_ns: u64) {
        let units_100ns = (duration_ns / 100) as i64;
        if units_100ns <= 0 {
            return;
        }
        // Negative due time = relative interval in 100-nanosecond units.
        let due_time = -units_100ns;
        // SAFETY: `self.handle` is a valid waitable timer handle owned by `Self`;
        // `due_time` points to a valid `i64` for the duration of the call.
        let ok = unsafe { SetWaitableTimerEx(self.handle, &due_time, 0, None, None, None, 0) };
        if ok.is_ok() {
            // SAFETY: Waits on our own valid waitable timer handle (bounded by 5 s safety cap).
            let _ = unsafe { WaitForSingleObject(self.handle, 5_000) } == WAIT_OBJECT_0;
        }
    }

    /// Sleeps for `duration_ns` using the high-resolution waitable timer plus a
    /// `< 50 µs` QPC spin-tail (`std::hint::spin_loop()`).
    pub fn sleep_precise_ns(&mut self, duration_ns: u64) {
        let target = self.clock.now_ns().saturating_add(duration_ns);
        self.wait_until_ns(target);
    }
}

impl PacingClock for HighResTimer {
    #[inline]
    fn now_ns(&self) -> u64 {
        self.clock.now_ns()
    }

    fn wait_until_ns(&mut self, target_ns: u64) {
        let now = self.clock.now_ns();
        if now >= target_ns {
            return;
        }
        let remaining = target_ns - now;
        if remaining > SPIN_TAIL_NS {
            // Leave a 45 µs spin tail so the kernel wakeup jitter never overshoots
            // the target deadline by a coarse tick.
            self.sleep_kernel_ns(remaining - SPIN_TAIL_NS);
        }
        while self.clock.now_ns() < target_ns {
            std::hint::spin_loop();
        }
    }
}

impl Drop for HighResTimer {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            // SAFETY: `self.handle` is owned exclusively by `Self` and closed once.
            let _ = unsafe { CloseHandle(self.handle) };
            self.handle = HANDLE::default();
        }
    }
}

/// Exact rational phase-locked pacer: schedules every tick at
/// `epoch_ns + floor(tick * period_num_ns / period_den)` so fractional periods
/// (such as `2.666666... ms` for 128 samples @ 48 kHz = `8_000_000 / 3 ns` or
/// `5.333333... ms` for 256 samples @ 48 kHz = `16_000_000 / 3 ns`) accumulate
/// **zero** clock drift over arbitrary multi-hour sessions.
pub struct PhaseLockedPacer<C: PacingClock> {
    clock: C,
    epoch_ns: u64,
    tick: u64,
    period_num_ns: u128,
    period_den: u128,
    max_catchup_ticks: u64,
    last_jitter_ns: i64,
    max_abs_jitter_ns: u64,
}

impl<C: PacingClock> PhaseLockedPacer<C> {
    /// Creates a pacer for an exact rational period `period_num_ns / period_den` nanoseconds.
    pub fn from_rational_ns(clock: C, period_num_ns: u128, period_den: u128) -> Self {
        let epoch_ns = clock.now_ns();
        Self {
            clock,
            epoch_ns,
            tick: 0,
            period_num_ns: period_num_ns.max(1),
            period_den: period_den.max(1),
            max_catchup_ticks: 8,
            last_jitter_ns: 0,
            max_abs_jitter_ns: 0,
        }
    }

    /// Creates a pacer locked to `frames_per_tick` PCM frames at `sample_rate_hz`.
    /// Example: `128` frames @ `48_000 Hz` = exact `2,666,666.666... ns` (`128_000_000_000 / 48_000`).
    pub fn from_audio_rate(clock: C, frames_per_tick: u64, sample_rate_hz: u32) -> Self {
        let num = u128::from(frames_per_tick.max(1)) * 1_000_000_000u128;
        let den = u128::from(sample_rate_hz.max(1));
        Self::from_rational_ns(clock, num, den)
    }

    /// Resets the phase epoch to `clock.now_ns()` (e.g., on stream restart/resync).
    pub fn reset(&mut self) {
        self.epoch_ns = self.clock.now_ns();
        self.tick = 0;
        self.last_jitter_ns = 0;
        self.max_abs_jitter_ns = 0;
    }

    /// Exact ideal deadline in nanoseconds for tick `k`.
    #[inline]
    pub fn deadline_ns(&self, k: u64) -> u64 {
        let offset = (u128::from(k) * self.period_num_ns) / self.period_den;
        self.epoch_ns.saturating_add(offset as u64)
    }

    /// Waits until the next phase-locked deadline and returns `(actual_now_ns, signed_error_ns)`.
    ///
    /// If the host stalled longer than `max_catchup_ticks` periods (e.g., debugger
    /// pause or system sleep), re-anchors the phase epoch cleanly instead of
    /// bursting stale catch-up packets.
    pub fn wait_next(&mut self) -> (u64, i64) {
        self.tick = self.tick.saturating_add(1);
        let target = self.deadline_ns(self.tick);
        let before = self.clock.now_ns();
        let period_floor = (self.period_num_ns / self.period_den).max(1) as u64;
        if before > target.saturating_add(period_floor.saturating_mul(self.max_catchup_ticks)) {
            // Re-anchor after a gross system stall (> max_catchup_ticks behind).
            self.epoch_ns = before;
            self.tick = 0;
            self.last_jitter_ns = 0;
            return (before, 0);
        }
        self.clock.wait_until_ns(target);
        let actual = self.clock.now_ns();
        let err = (actual as i128 - target as i128).clamp(i64::MIN as i128, i64::MAX as i128) as i64;
        self.last_jitter_ns = err;
        self.max_abs_jitter_ns = self.max_abs_jitter_ns.max(err.unsigned_abs());
        (actual, err)
    }

    pub fn ticks(&self) -> u64 {
        self.tick
    }

    pub fn epoch_ns(&self) -> u64 {
        self.epoch_ns
    }

    pub fn last_jitter_ns(&self) -> i64 {
        self.last_jitter_ns
    }

    pub fn max_abs_jitter_ns(&self) -> u64 {
        self.max_abs_jitter_ns
    }

    pub fn clock(&self) -> &C {
        &self.clock
    }
}

/// Deterministic virtual clock with optional synthetic wakeup jitter for
/// accelerated multi-hour drift verification in CI & integration tests.
#[derive(Debug, Clone)]
pub struct VirtualClock {
    now_ns: u64,
    prng: u64,
    max_jitter_ns: u64,
}

impl VirtualClock {
    pub fn new(start_ns: u64, max_jitter_ns: u64) -> Self {
        Self { now_ns: start_ns, prng: 0xD1B5_4A32_D192_ED03, max_jitter_ns }
    }

    pub fn advance(&mut self, delta_ns: u64) {
        self.now_ns = self.now_ns.saturating_add(delta_ns);
    }

    fn next_jitter(&mut self) -> u64 {
        if self.max_jitter_ns == 0 {
            return 0;
        }
        let mut x = self.prng;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.prng = x;
        let r = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
        // Simulate bounded kernel wakeup overshoot in [0, max_jitter_ns].
        r % (self.max_jitter_ns + 1)
    }
}

impl PacingClock for VirtualClock {
    #[inline]
    fn now_ns(&self) -> u64 {
        self.now_ns
    }

    fn wait_until_ns(&mut self, target_ns: u64) {
        if target_ns > self.now_ns {
            self.now_ns = target_ns.saturating_add(self.next_jitter());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qpc_clock_is_monotonic_and_hires_timer_sleeps_accurately() {
        let qpc = QpcClock::new();
        assert!(qpc.frequency_hz() >= 1_000_000, "unexpected QPC frequency {}", qpc.frequency_hz());
        let t0 = qpc.now_ns();
        let mut timer = HighResTimer::new().expect("CreateWaitableTimerExW");
        timer.sleep_precise_ns(2_000_000); // 2 ms
        let t1 = qpc.now_ns();
        assert!(t1 >= t0 + 1_900_000, "woke too early: delta={} ns", t1.saturating_sub(t0));
    }

    #[test]
    fn phase_locked_pacer_has_zero_cumulative_drift_over_one_virtual_hour() {
        // 187.5 LDAC 990 packets/sec (256 PCM frames @ 48 kHz = 5.333333... ms)
        // Over 1 full hour = 675,000 exact packets = 3,600,000,000,000 ns.
        // Inject up to 30 µs random OS wakeup overshoot on every single packet.
        let vclock = VirtualClock::new(1_000_000_000, 30_000);
        let mut pacer = PhaseLockedPacer::from_audio_rate(vclock, 256, 48_000);
        let start = pacer.epoch_ns();
        let total_packets: u64 = 675_000;
        for _ in 0..total_packets {
            let _ = pacer.wait_next();
        }
        let actual_elapsed_ns = pacer.clock().now_ns() - start;
        let ideal_elapsed_ns: u64 = 3_600_000_000_000;
        let cumulative_drift_ns = actual_elapsed_ns.abs_diff(ideal_elapsed_ns);
        // Must stay strictly under 0.1 ms (100,000 ns) after 1 full hour!
        assert!(
            cumulative_drift_ns < 100_000,
            "1-hour cumulative drift too high: {cumulative_drift_ns} ns (ideal={ideal_elapsed_ns}, actual={actual_elapsed_ns})"
        );
        assert_eq!(pacer.ticks(), total_packets);
    }
}
