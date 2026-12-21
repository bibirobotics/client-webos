//! Bench: keeps each picture's feed away from the panel's refresh boundary.
//!
//! Under the latency intent NDL shows a picture at the first refresh after it is fed. Pictures
//! that arrive close to a refresh land on one side of it or the other with the network's
//! jitter, so a 60 fps stream on a 120 Hz panel shows one picture for one refresh and the next
//! for three instead of two each: a judder. The panel's refresh grid is public: the kernel
//! stamps the graphics plane's vsync, in `CLOCK_MONOTONIC`, in `/sys/class/graphics/fb0/vsync_event`
//! (readable by the app, and on the same grid as the video plane).
//!
//! While on, the stage tracks the pictures' arrival phase on that grid, smoothed, and holds each
//! picture by one constant delay that puts the smoothed phase at a chosen target. Jitter then
//! spreads around the target, half a refresh from the boundary. The delay moves only when the
//! phase drifts a quarter refresh off the target (the host's and the TV's clocks differ slightly),
//! so it costs 0 to one refresh, about half a refresh on average.
//!
//! - A `vsync_phase` file in the app directory turns it on: the target phase in microseconds
//!   after the graphics vsync, `0` to one refresh. Missing, empty or `off`: off. It is read once
//!   a second. Where NDL latches the video plane is not known, so the target is found by trial.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Once;
use std::time::Duration;

const FILE: &str = "/media/developer/apps/usr/palm/applications/io.unom.punktfunk.client-webos/vsync_phase";
// The jail mounts `/sys/devices`, not `/sys/class/graphics`.
const VSYNC_EVENT: &str = "/sys/devices/virtual/graphics/fb0/vsync_event";
const POLL: Duration = Duration::from_secs(1);
/// The smoothing of the arrival phase: each picture moves the mean by this fraction of its offset.
const SMOOTHING: i64 = 16;

/// What the reader thread last saw. A read of `vsync_event` blocks until the next flip of the
/// graphics plane, up to two refreshes, so the video thread never reads it itself.
static TARGET_NS: AtomicI64 = AtomicI64::new(-1);
static ANCHOR_NS: AtomicI64 = AtomicI64::new(0);
static PERIOD_NS: AtomicI64 = AtomicI64::new(0);
static READER: Once = Once::new();

pub(super) struct VsyncLock {
    /// The target phase on the vsync grid, when on.
    target_ns: Option<i64>,
    /// The smoothed arrival phase on the grid, before the delay.
    mean_ns: Option<i64>,
    delay_ns: i64,
}

impl VsyncLock {
    pub(super) fn new(refresh: Duration) -> Self {
        let nominal_ns = i64::try_from(refresh.as_nanos()).unwrap_or(8_333_333).max(1);
        READER.call_once(|| {
            PERIOD_NS.store(nominal_ns, Ordering::Relaxed);
            let spawned = std::thread::Builder::new()
                .name("vsync-lock".to_owned())
                .spawn(move || read_forever(nominal_ns));
            if let Err(e) = spawned {
                tracing::warn!("vsync lock: no reader thread: {e}");
            }
        });
        Self {
            target_ns: None,
            mean_ns: None,
            delay_ns: 0,
        }
    }

    /// How long to hold the picture about to be fed, when on.
    pub(super) fn delay(&mut self) -> Option<Duration> {
        let target = Some(TARGET_NS.load(Ordering::Relaxed)).filter(|&ns| ns >= 0);
        if target != self.target_ns {
            tracing::info!(target_us = target.map(|ns| ns / 1000), "vsync lock: setting read");
            self.target_ns = target;
            self.mean_ns = None;
        }
        let target = target?;
        let anchor = Some(ANCHOR_NS.load(Ordering::Relaxed)).filter(|&ns| ns > 0)?;
        let period = PERIOD_NS.load(Ordering::Relaxed).max(1);
        let phase = (monotonic_ns() - anchor).rem_euclid(period);
        let mean = match self.mean_ns {
            Some(mean) => (mean + wrap(phase - mean, period) / SMOOTHING).rem_euclid(period),
            None => phase,
        };
        let fresh = self.mean_ns.is_none();
        self.mean_ns = Some(mean);
        if fresh || wrap(mean + self.delay_ns - target, period).abs() > period / 4 {
            self.delay_ns = (target - mean).rem_euclid(period);
            tracing::info!(
                phase_us = mean / 1000,
                target_us = target / 1000,
                delay_us = self.delay_ns / 1000,
                period_ns = period,
                "vsync lock: delay set"
            );
        }
        u64::try_from(self.delay_ns)
            .ok()
            .filter(|&ns| ns > 0)
            .map(Duration::from_nanos)
    }
}

/// The reader thread: the setting and, while on, a vsync stamp, once per [`POLL`].
fn read_forever(nominal_ns: i64) {
    // The stamp the period is measured from, kept until one comes a second or more later.
    let mut first: Option<i64> = None;
    loop {
        let target = std::fs::read_to_string(FILE)
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .filter(|&us| us >= 0)
            .map_or(-1, |us| (us * 1000).rem_euclid(nominal_ns));
        TARGET_NS.store(target, Ordering::Relaxed);
        if target >= 0 {
            if let Some(stamp) = read_vsync() {
                ANCHOR_NS.store(stamp, Ordering::Relaxed);
                match first {
                    Some(old) if stamp - old > 1_000_000_000 => {
                        let span = stamp - old;
                        let period = span / ((span + nominal_ns / 2) / nominal_ns);
                        // Two stamps far enough apart that the refresh count is certain.
                        if (period - nominal_ns).abs() < nominal_ns / 1000 {
                            PERIOD_NS.store(period, Ordering::Relaxed);
                        }
                    }
                    Some(_) => {}
                    None => first = Some(stamp),
                }
            }
        }
        std::thread::sleep(POLL);
    }
}

/// `x` brought into a half period either side of zero.
fn wrap(x: i64, period: i64) -> i64 {
    let r = x.rem_euclid(period);
    if r > period / 2 {
        r - period
    } else {
        r
    }
}

fn read_vsync() -> Option<i64> {
    let text = std::fs::read_to_string(VSYNC_EVENT).ok()?;
    text.trim().rsplit('=').next()?.parse().ok()
}

fn monotonic_ns() -> i64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `ts` is a valid, writable timespec for the call.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    i64::from(ts.tv_sec) * 1_000_000_000 + i64::from(ts.tv_nsec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_into_half_a_period() {
        assert_eq!(wrap(1, 10), 1);
        assert_eq!(wrap(6, 10), -4);
        assert_eq!(wrap(-6, 10), 4);
        assert_eq!(wrap(5, 10), 5);
    }
}
