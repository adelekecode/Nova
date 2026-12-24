//! The clock that leases and votes count with. Nobody can set it, and it goes on while the system is suspended:
//! `CLOCK_BOOTTIME` on Linux and `CLOCK_MONOTONIC` on macOS. The clock of `Instant` stands still meanwhile on both, so a
//! primary that wakes up would still trust a lease that ended while it slept, and confirm writes that another primary
//! has taken over from. A machine that its host pauses may not notice even by this clock.

/// Milliseconds since some moment, such as when the system started.
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
pub(super) fn steady_ms() -> u64 {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let clock = rustix::time::ClockId::Boottime;
    #[cfg(target_vendor = "apple")]
    let clock = rustix::time::ClockId::Monotonic;
    let time = rustix::time::clock_gettime(clock);
    let seconds = u64::try_from(time.tv_sec).unwrap_or(0);
    let millis = u64::try_from(time.tv_nsec).unwrap_or(0) / 1_000_000;
    seconds.saturating_mul(1000).saturating_add(millis)
}

/// Milliseconds since the first call. Elsewhere, the clock of `Instant` is the best that is known.
#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
pub(super) fn steady_ms() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let start = START.get_or_init(std::time::Instant::now);
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Milliseconds since `at`, a time of [`steady_ms`].
pub(super) fn since_ms(at: u64) -> u64 {
    steady_ms().saturating_sub(at)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{since_ms, steady_ms};

    #[test]
    fn the_clock_moves_on_with_time() {
        let (started, at) = (Instant::now(), steady_ms());
        std::thread::sleep(Duration::from_millis(50));
        let passed = since_ms(at);
        let measured = u64::try_from(started.elapsed().as_millis()).unwrap();
        assert!(passed >= 50, "{passed}");
        // Both are rounded down, and `Instant` measured around it.
        assert!(passed <= measured + 1, "{passed} {measured}");
    }
}
