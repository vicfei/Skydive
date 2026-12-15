//! Clocks (design §5.1).
//!
//! Every `*_mono_ns` value in the system comes from a [`Clock`]. Production
//! uses `CLOCK_BOOTTIME`, which keeps counting across suspend; tests use a
//! virtual clock driven by Tokio's paused time, so that timestamps and timers
//! can never disagree.

use std::sync::Arc;

/// A source of monotonic and wall-clock time plus the identity of this boot.
pub trait Clock: Send + Sync + 'static {
    /// Nanoseconds since an arbitrary fixed point of one boot.
    fn now_mono_ns(&self) -> u64;
    /// Unix time in nanoseconds, for cross-boot correlation only.
    fn now_wall_ns(&self) -> i64;
    /// The kernel's boot identifier. Monotonic values are comparable only within one boot.
    fn boot_id(&self) -> &str;
}

/// The production clock: `CLOCK_BOOTTIME` and the kernel's `boot_id`.
pub struct BoottimeClock {
    boot_id: String,
}

impl BoottimeClock {
    pub fn new() -> Self {
        let boot_id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .map_or_default(|s| s.trim().to_owned());
        Self { boot_id }
    }
}

impl Default for BoottimeClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for BoottimeClock {
    fn now_mono_ns(&self) -> u64 {
        let ts = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
        u64::try_from(ts.tv_sec).unwrap_or_default() * 1_000_000_000
            + u64::try_from(ts.tv_nsec).unwrap_or_default()
    }

    fn now_wall_ns(&self) -> i64 {
        let ts = rustix::time::clock_gettime(rustix::time::ClockId::Realtime);
        ts.tv_sec * 1_000_000_000 + ts.tv_nsec
    }

    fn boot_id(&self) -> &str {
        &self.boot_id
    }
}

/// The test clock: monotonic time is Tokio's (possibly paused) time since the
/// clock was created, so `tokio::time::advance` moves it forward together with every timer.
#[derive(Clone)]
pub struct VirtualClock {
    start: tokio::time::Instant,
    wall_base: i64,
    boot_id: Arc<String>,
}

impl VirtualClock {
    pub fn new() -> Self {
        Self::with_boot_id("virtual-boot".to_owned())
    }

    pub fn with_boot_id(boot_id: String) -> Self {
        Self {
            start: tokio::time::Instant::now(),
            wall_base: 1_700_000_000_000_000_000,
            boot_id: Arc::new(boot_id),
        }
    }

    /// A new clock that shares this clock's time origin but reports another boot,
    /// which is what a restart looks like to persisted monotonic values.
    pub fn restarted(&self) -> Self {
        Self {
            start: self.start,
            wall_base: self.wall_base,
            boot_id: Arc::new(format!("{}-restart", self.boot_id)),
        }
    }

    /// The Tokio instant at which a monotonic deadline falls.
    pub fn instant_at(&self, mono_ns: u64) -> tokio::time::Instant {
        self.start + std::time::Duration::from_nanos(mono_ns)
    }

    /// The monotonic value of a Tokio instant.
    pub fn mono_at(&self, instant: tokio::time::Instant) -> u64 {
        u64::try_from(instant.duration_since(self.start).as_nanos()).unwrap_or(u64::MAX)
    }
}

impl Default for VirtualClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for VirtualClock {
    fn now_mono_ns(&self) -> u64 {
        tokio::time::Instant::now()
            .checked_duration_since(self.start)
            .map_or_default(|d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
    }

    fn now_wall_ns(&self) -> i64 {
        self.wall_base + i64::try_from(self.now_mono_ns()).unwrap_or(i64::MAX)
    }

    fn boot_id(&self) -> &str {
        &self.boot_id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boottime_clock_is_monotonic() {
        let clock = BoottimeClock::new();
        let a = clock.now_mono_ns();
        let b = clock.now_mono_ns();
        assert!(b >= a);
        assert!(clock.now_wall_ns() > 1_600_000_000_000_000_000);
    }

    #[tokio::test(start_paused = true)]
    async fn virtual_clock_follows_paused_time() {
        let clock = VirtualClock::new();
        let a = clock.now_mono_ns();
        tokio::time::advance(std::time::Duration::from_millis(50)).await;
        let b = clock.now_mono_ns();
        assert_eq!(b - a, 50_000_000);
        assert_eq!(clock.instant_at(b), tokio::time::Instant::now());
    }
}
