//! Where a late picture lost its time, for the log: on the host, on the network or in this app.
//!
//! The vsync lock keeps a small reserve, and a picture that takes longer than that to come misses
//! its slot: the panel repeats the one before it. The host says for each picture how long it kept
//! it, which leaves the other two parts to measure here.

use std::collections::VecDeque;

use punktfunk_core::quic::HostTiming;

/// Pictures waiting for their host timing, and timings waiting for their picture: either comes first.
const WAITING: usize = 32;
/// Over the usual by this much is late. The lock's reserve is about 1 to 2 ms.
const LATE_US: i64 = 1500;
/// A picture moves the usual by one part in this many.
const SMOOTH: i64 = 32;

/// One picture's way here, µs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Trip {
    /// Capture to the last packet sent.
    host: i64,
    /// Last packet sent to the picture whole. Off by the clock error, the same for all.
    network: i64,
    /// Picture whole to this app's video thread taking it.
    app: i64,
}

impl Trip {
    fn total(self) -> i64 {
        self.host + self.network + self.app
    }

    fn over(self, usual: Self) -> Self {
        Self {
            host: self.host - usual.host,
            network: self.network - usual.network,
            app: self.app - usual.app,
        }
    }
}

/// A picture as the video thread takes its last piece. Unix ns.
pub(super) struct Arrival {
    pub(super) index: u32,
    pub(super) pts_ns: u64,
    pub(super) received_ns: u64,
    pub(super) taken_ns: u64,
}

/// Follows every picture and logs the late ones.
#[derive(Default)]
pub(super) struct LateLog {
    pictures: VecDeque<Arrival>,
    /// With the clock offset each came at.
    timings: VecDeque<(HostTiming, i64)>,
    usual: Option<Trip>,
    /// Trips measured since the last line, and the longest of them over the usual.
    measured: u32,
    worst: i64,
}

impl LateLog {
    /// What was measured since the last call: a quiet log must not pass for an even stream.
    pub(super) fn take_line(&mut self) -> String {
        let usual = self.usual.unwrap_or_default();
        let line = format!(
            "{} measured, usual host={} network={} app={}us, worst {:+}us",
            self.measured, usual.host, usual.network, usual.app, self.worst,
        );
        self.measured = 0;
        self.worst = 0;
        line
    }

    pub(super) fn arrived(&mut self, picture: Arrival) {
        let timing = self.timings.iter().position(|(t, _)| t.pts_ns == picture.pts_ns);
        if let Some((timing, offset_ns)) = timing.and_then(|at| self.timings.drain(..=at).next_back()) {
            self.met(&picture, &timing, offset_ns);
            return;
        }
        if self.pictures.len() == WAITING {
            self.pictures.pop_front();
        }
        self.pictures.push_back(picture);
    }

    /// The host's word on a picture. `offset_ns` is its clock less ours.
    pub(super) fn timed(&mut self, timing: HostTiming, offset_ns: i64) {
        let picture = self.pictures.iter().position(|p| p.pts_ns == timing.pts_ns);
        if let Some(picture) = picture.and_then(|at| self.pictures.drain(..=at).next_back()) {
            self.met(&picture, &timing, offset_ns);
            return;
        }
        if self.timings.len() == WAITING {
            self.timings.pop_front();
        }
        self.timings.push_back((timing, offset_ns));
    }

    fn met(&mut self, picture: &Arrival, timing: &HostTiming, offset_ns: i64) {
        let host = i64::from(timing.host_us);
        let trip = Trip {
            host,
            network: (since(picture.received_ns, picture.pts_ns) + offset_ns) / 1000 - host,
            app: since(picture.taken_ns, picture.received_ns) / 1000,
        };
        if let Some(over) = self.judge(trip) {
            let stages = timing.stages.map(|s| (s.queue_us, s.encode_us, s.pace_us));
            tracing::debug!(
                "late picture {}: {:+}us (host {:+} network {:+} app {:+}) host queue/encode/pace={stages:?}",
                picture.index,
                over.total(),
                over.host,
                over.network,
                over.app,
            );
        }
    }

    /// How far over the usual a late trip is. The others move the usual.
    fn judge(&mut self, trip: Trip) -> Option<Trip> {
        let usual = self.usual.get_or_insert(trip);
        let over = trip.over(*usual);
        // A late one still counts for a little, or a lasting change would read as late for ever.
        let limit = |us: i64| us.clamp(-LATE_US, LATE_US) / SMOOTH;
        usual.host += limit(over.host);
        usual.network += limit(over.network);
        usual.app += limit(over.app);
        self.measured += 1;
        self.worst = self.worst.max(over.total());
        (over.total() > LATE_US).then_some(over)
    }
}

/// `later - earlier`, ns, either way round.
fn since(later: u64, earlier: u64) -> i64 {
    later.wrapping_sub(earlier) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    const USUAL: Trip = Trip {
        host: 11_500,
        network: 3_200,
        app: 100,
    };

    #[test]
    fn only_a_trip_well_over_the_usual_is_late_and_its_part_is_named() {
        let mut log = LateLog::default();
        for _ in 0..100 {
            assert_eq!(log.judge(USUAL), None);
        }
        let slow = Trip {
            network: USUAL.network + 4_000,
            ..USUAL
        };
        let over = log.judge(slow).unwrap();
        assert_eq!((over.host, over.network, over.app), (0, 4_000, 0));
        assert_eq!(log.judge(USUAL), None);
        assert_eq!((log.measured, log.worst), (102, 4_000));
        log.take_line();
        assert_eq!((log.measured, log.worst), (0, 0));
    }

    #[test]
    fn a_lasting_change_becomes_the_usual() {
        let mut log = LateLog::default();
        log.judge(USUAL);
        let slower = Trip {
            host: USUAL.host + 5_000,
            ..USUAL
        };
        let late = (0..300).filter(|_| log.judge(slower).is_some()).count();
        assert!(late > 10 && late < 120, "{late}");
    }

    fn picture(index: u32) -> Arrival {
        let pts_ns = u64::from(index) * 16_000_000;
        Arrival {
            index,
            pts_ns,
            received_ns: pts_ns + 15_000_000,
            taken_ns: pts_ns + 15_100_000,
        }
    }

    fn timing(index: u32) -> HostTiming {
        HostTiming {
            pts_ns: u64::from(index) * 16_000_000,
            host_us: 11_000,
            stages: None,
        }
    }

    #[test]
    fn a_picture_and_its_timing_meet_whichever_comes_first() {
        let trip = Trip {
            host: 11_000,
            network: 4_000,
            app: 100,
        };
        let mut log = LateLog::default();
        (1..=3).for_each(|index| log.arrived(picture(index)));
        log.timed(timing(2), 0);
        assert_eq!((log.pictures.len(), log.usual), (1, Some(trip)));

        let mut log = LateLog::default();
        (1..=3).for_each(|index| log.timed(timing(index), 0));
        log.arrived(picture(2));
        assert_eq!((log.timings.len(), log.usual), (1, Some(trip)));
    }
}
