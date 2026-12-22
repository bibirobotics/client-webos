//! Keeps a set bitrate whole when the game runs at half the stream's rate.
//!
//! The encoder gives each picture the bitrate divided by the stream's refresh rate, so a 60 fps
//! game on a 120 Hz stream spends half the bitrate and its busy pictures get half the bits. While
//! pictures come at half the rate or less, the host is asked for twice the bitrate, up to
//! [`CEILING_KBPS`]; the wire then carries half of that. The encoder takes the change in place,
//! without a keyframe.
//!
//! Going back is quick, a few pictures: at the full rate the raised one could overrun the link.
//!
//! Bench: a `no_boost` file in the app directory holds the set bitrate while it is there, to
//! compare both within one stream. The vsync lock's reader thread looks for it.

use std::sync::atomic::{AtomicBool, Ordering};

pub(super) const OFF_FILE: &str = "/media/developer/apps/usr/palm/applications/io.unom.punktfunk.client-webos/no_boost";
/// Whether [`OFF_FILE`] is there.
pub(super) static OFF: AtomicBool = AtomicBool::new(false);

/// Half of it is what the wire carries. Filmed on a C1 at 300 Mbps, the heavier pictures came late for
/// their refresh and 2 a second stayed one too long, against 0.3 at 150; the input lag was the same.
const CEILING_KBPS: u32 = 250_000;
/// How long pictures stay spaced before the rate goes up, and between two asks.
const SETTLE_NS: u64 = 2_000_000_000;
/// Close pictures in a row that bring the rate back. A late one makes a single short interval.
const CLOSE_RUN: u32 = 4;

/// What the host should be asked for, from the pictures' own stamps.
#[derive(Debug, Default)]
pub(super) struct Boost {
    last_pts: Option<u64>,
    /// Where the current stretch of spaced pictures began.
    spaced_since: Option<u64>,
    close: u32,
    asked_at: Option<u64>,
}

impl Boost {
    /// Takes a picture stamped `pts_ns`. `set` is the player's bitrate and `live` the host's
    /// current one. Returns the rate to ask for, if it should change.
    pub(super) fn on_picture(&mut self, pts_ns: u64, hz: u32, set: u32, live: u32) -> Option<u32> {
        let last = self.last_pts.replace(pts_ns)?;
        if set == 0 || live == 0 || hz == 0 {
            return None;
        }
        let refresh = 1_000_000_000 / u64::from(hz);
        // The host stamps whole milliseconds: halfway between one refresh and two.
        if pts_ns.saturating_sub(last) * 2 < refresh * 3 {
            self.close += 1;
        } else {
            self.close = 0;
            self.spaced_since.get_or_insert(pts_ns);
        }
        if self.close >= CLOSE_RUN || OFF.load(Ordering::Relaxed) {
            self.spaced_since = None;
        }
        let spaced = self
            .spaced_since
            .is_some_and(|since| pts_ns.saturating_sub(since) >= SETTLE_NS);
        // A manual pick at the ceiling has nothing to gain.
        let raised = set.saturating_mul(2).min(CEILING_KBPS.max(set));
        let (want, wait) = if spaced && live < raised {
            (raised, SETTLE_NS)
        } else if self.spaced_since.is_none() && live > set {
            (set, SETTLE_NS / 10)
        } else {
            return None;
        };
        if self.asked_at.is_some_and(|at| pts_ns.saturating_sub(at) < wait) {
            return None;
        }
        self.asked_at = Some(pts_ns);
        Some(want)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    /// Feeds `count` pictures `gap` ms apart to a host that grants every ask; returns the asks.
    fn feed(boost: &mut Boost, now: &mut u64, live: &mut u32, set: u32, gap: u64, count: u32) -> Vec<u32> {
        let mut asks = Vec::new();
        for _ in 0..count {
            *now += gap * MS;
            if let Some(kbps) = boost.on_picture(*now, 120, set, *live) {
                *live = kbps;
                asks.push(kbps);
            }
        }
        asks
    }

    #[test]
    fn half_rate_doubles_once_and_full_rate_goes_back_at_once() {
        let (mut boost, mut now, mut live) = (Boost::default(), 0, 150_000);
        assert!(feed(&mut boost, &mut now, &mut live, 150_000, 17, 100).is_empty());
        assert_eq!(feed(&mut boost, &mut now, &mut live, 150_000, 17, 200), [250_000]);
        assert_eq!(feed(&mut boost, &mut now, &mut live, 150_000, 8, 4), [150_000]);
        assert!(feed(&mut boost, &mut now, &mut live, 150_000, 8, 500).is_empty());
    }

    #[test]
    fn a_late_picture_changes_nothing() {
        let (mut boost, mut now, mut live) = (Boost::default(), 0, 150_000);
        feed(&mut boost, &mut now, &mut live, 150_000, 17, 200);
        assert_eq!(live, 250_000);
        for _ in 0..50 {
            assert!(feed(&mut boost, &mut now, &mut live, 150_000, 26, 1).is_empty());
            assert!(feed(&mut boost, &mut now, &mut live, 150_000, 8, 1).is_empty());
            assert!(feed(&mut boost, &mut now, &mut live, 150_000, 17, 5).is_empty());
        }
    }

    #[test]
    fn the_ceiling_holds_and_never_lowers_a_pick() {
        for (set, expected) in [
            (100_000, vec![200_000]),
            (200_000, vec![250_000]),
            (250_000, vec![]),
            (320_000, vec![]),
        ] {
            let (mut boost, mut now, mut live) = (Boost::default(), 0, set);
            assert_eq!(feed(&mut boost, &mut now, &mut live, set, 17, 400), expected);
        }
    }

    #[test]
    fn a_refused_climb_is_asked_again_without_a_flood() {
        let mut boost = Boost::default();
        let asks = (1..=600u64)
            .filter(|n| boost.on_picture(n * 17 * MS, 120, 150_000, 150_000).is_some())
            .count();
        assert!((3..=5).contains(&asks), "{asks}");
    }

    #[test]
    fn a_60_hz_stream_is_left_alone() {
        let mut boost = Boost::default();
        assert!((1..=600u64).all(|n| boost.on_picture(n * 17 * MS, 60, 125_000, 125_000).is_none()));
    }
}
