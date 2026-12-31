//! Bench: feeds each picture at a fixed place on the panel's refresh grid.
//!
//! Under the latency intent NDL shows a picture at the first refresh after it is fed. Pictures
//! that arrive close to a refresh land on one side of it or the other with the network's
//! jitter, so a 60 fps stream on a 120 Hz panel shows one picture for one refresh and the next
//! for three instead of two each: a judder. The panel's refresh grid is public: the kernel
//! stamps the graphics plane's vsync, in `CLOCK_MONOTONIC`, in `vsync_event` (readable by the
//! app, and on the same grid as the video plane).
//!
//! While on, each picture gets a release time instead of going out as it arrives:
//!
//! - its expected arrival is the host's stamp plus the smoothed transit time, which leaves the
//!   network's jitter out. It is timed as it comes off the network, not as the video thread takes
//!   it up: after a stall the pictures queue, and their wait would pass for a longer transit and
//!   keep the queue standing;
//! - its slot is a grid point (one per refresh, at the target phase) near that arrival plus a hold
//!   of 0 to one refresh, itself moved slowly so that the slots stay centred. A game at half the
//!   panel's rate can get more, against the network's jitter ([`MARGIN_FILE`]). The slots keep the
//!   stream's own cadence and give up a refresh only when that leaves them well off;
//! - a picture ahead of its slot waits for it; one behind goes out at once, which still makes the
//!   same refresh unless it is most of a refresh late, and then it takes the next slot. A queue
//!   goes out one picture a refresh where the game leaves refreshes free, else all at once.
//!
//! The target sits after the point where NDL takes a picture for the next refresh, which leaves
//! late pictures most of a refresh. Filming a C1 while recording the feeds put that point 3.3 ms
//! after the graphics vsync, spread from 2.5 to 4.5 ms.
//!
//! - A `vsync_phase` file in the app directory turns it on: the target phase in microseconds
//!   after the graphics vsync, then, if wanted, the one under black-frame insertion. `off`, alone or
//!   before the numbers, or no file: off. It is read four times a second.
//! - The pad chord Create/Back + L3 + LB turns it on and off, and rewrites the file.
//! - A light picture of a 60 fps game waits past its slot, to be shown as late as a heavy one
//!   ([`super::weight_hold`]).
//! - A panel that stays off its nominal rate is told to the user, lock or no lock ([`RateWatch`]):
//!   the stream cannot fit it, and a restart of the TV has brought it back.
//! - Black-frame insertion needs the grid, so the lock runs with it whatever the file says. Pictures
//!   then keep to every other refresh ([`Grid::lit`]): one moved by a single refresh would put two
//!   lit or two black ones side by side, which shows as a flicker.

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Mutex, Once, PoisonError};
use std::time::{Duration, Instant};

use super::black_frame;
use super::weight_hold::{self, WeightHold};
use crate::session::boost;

const FILE: &str = "/media/developer/apps/usr/palm/applications/io.unom.punktfunk.client-webos/vsync_phase";
/// The least hold in µs for pictures at least [`SPACED`] apart; no file: 0. `off`: the hold may go
/// [`SLACK_NS`] below 0. Read like [`FILE`]. The hold drifts through its whole range with the clocks,
/// and near 0 jitter alone makes pictures late; but all of it is input lag. Below 0, a picture that is
/// only just late for a slot goes out at once for that refresh rather than wait for the next: the range
/// is lower by as much, and so is the mean hold.
const MARGIN_FILE: &str = "/media/developer/apps/usr/palm/applications/io.unom.punktfunk.client-webos/vsync_margin";
/// Past this the hold could reach a 60 fps game's next picture.
const MARGIN_MAX_US: i64 = 6_000;
/// Past this a picture at the bottom of the range misses the refresh of an early target phase.
const MARGIN_MIN_US: i64 = -4_000;
// The jail mounts `/sys/devices`, not `/sys/class/graphics`.
const VSYNC_EVENT: &str = "/sys/devices/virtual/graphics/fb0/vsync_event";
const POLL: Duration = Duration::from_millis(250);
/// Turns of the reader thread between two sweeps of the streaming threads' priority.
const PRIORITY_TURNS: u32 = 20;
/// The target phase until the file names one: the best one filmed on a C1 at 120 Hz.
const DEFAULT_TARGET_US: i64 = 6_500;
/// The same under black-frame insertion, where black is fed a refresh after each picture: NDL drops a
/// picture it has not taken by then. Filmed on a C1, breaks in the alternation per second: 5.4 at
/// 4500 µs, 0.2 at 5500, 0.5 at 6500 and 1.2 at 7500.
const DEFAULT_LIT_TARGET_US: i64 = 5_500;
/// How much later a 60 fps game's pictures are fed in a 120 Hz stream. Captured on a C1 over eight
/// connections, this is 1 ms less lag with no more pictures lost than at 4500 µs; 2 ms later loses three
/// times as many. With a picture every refresh it makes some last two, so those keep the target.
const SPACED_LATER_US: i64 = 1_000;
/// Pictures the transit time and the hold are smoothed over.
const SMOOTHING: i64 = 64;
/// How far off its ideal time a slot may be, in hundredths of a refresh, before the cadence gives
/// way. The nearest grid point would be 50: near the midpoint, jitter alone would then flip it.
const CADENCE_SLACK: i64 = 75;
/// How near a whole number of steps the smoothed spacing must be for the game to be steady, in
/// hundredths of a step. See [`steps`].
const STEADY: i64 = 10;
/// How late a picture may be for its slot and still go out at once, in hundredths of a refresh.
const LATE: i64 = 85;
/// The same under black-frame insertion, where a picture that misses its refresh lands on the black
/// one's: NDL takes the next refresh's picture 53 to 71 hundredths after the slot, and the copy that
/// stands in for a late picture goes out at this point ([`super::black_frame`]).
pub(super) const LIT_LATE: u32 = 45;
/// How long before its slot a picture moved to the next lit refresh is fed: past the black one's
/// pickup, and ahead of the picture that owns the slot, which then takes over from it.
const LIT_LEAD: i64 = 25;
/// Stream intervals below this leave a refresh for black between a 60 fps game's pictures.
const LIT_INTERVAL_NS: i64 = 10_000_000;
/// How far the hold may leave its range before the slots move by one refresh.
const SLACK_NS: i64 = 1_000_000;
/// The spacing from which pictures get the margin, in hundredths of a refresh. Closer ones would wait
/// for each other: a picture is only taken up once the one before it is fed.
const SPACED: i64 = 150;
/// A transit time this far past the smoothed one is a new situation, not a stall, once
/// [`RESTART_RUN`] pictures in a row have it.
const RESTART_NS: i64 = 100_000_000;
const RESTART_RUN: u32 = 16;
/// How far ahead of its expected arrival a picture may be, in refreshes. Jitter only delays: past
/// this the smoothed transit was taken during a stall.
const EARLY: i64 = 2;

/// How far off its nominal rate the panel may be, in parts per million: past this the stream slips
/// a refresh every few seconds. The first seconds of a stream are often off, then settle.
const RATE_SLACK_PPM: i64 = 1_500;
/// Readings in a row, one per [`POLL`], before the rate is called off or back.
const RATE_READINGS: u32 = 40;
/// Without a picture for this long there is no stream to judge the panel under.
const STREAM_IDLE_NS: i64 = 2_000_000_000;

/// The setting, shared by the file's reader, the pad chord and the video thread.
static ON: AtomicBool = AtomicBool::new(false);
static TARGET_US: AtomicI64 = AtomicI64::new(DEFAULT_TARGET_US);
static LIT_TARGET_US: AtomicI64 = AtomicI64::new(DEFAULT_LIT_TARGET_US);
/// What the hold's range is raised by, in ns.
static MARGIN_NS: AtomicI64 = AtomicI64::new(0);
/// The stream's interval, which the refresh period is measured against.
static NOMINAL_NS: AtomicI64 = AtomicI64::new(0);
/// What the reader thread last saw. A read of `vsync_event` blocks until the next flip of the
/// graphics plane, up to two refreshes, so the video thread never reads it itself.
static ANCHOR_NS: AtomicI64 = AtomicI64::new(0);
static PERIOD_NS: AtomicI64 = AtomicI64::new(0);
static READER: Once = Once::new();
/// When the last picture arrived, and whether a new stream began since the reader last looked.
static PICTURE_NS: AtomicI64 = AtomicI64::new(0);
static NEW_STREAM: AtomicBool = AtomicBool::new(false);
static NOTICE: Mutex<Option<String>> = Mutex::new(None);

/// What there is to tell about the panel's rate, once, for the stream's toast.
pub fn take_panel_notice() -> Option<String> {
    NOTICE.lock().unwrap_or_else(PoisonError::into_inner).take()
}

/// The pad chord: on or off, written to the file. Returns the toast.
pub fn toggle_vsync_lock() -> String {
    let on = !ON.load(Ordering::Relaxed);
    let content = setting(
        on,
        TARGET_US.load(Ordering::Relaxed),
        LIT_TARGET_US.load(Ordering::Relaxed),
    );
    if let Err(e) = std::fs::write(FILE, content) {
        tracing::warn!("vsync lock: could not save the setting: {e}");
    }
    ON.store(on, Ordering::Relaxed);
    let text = match (on, black_frame::armed()) {
        (true, _) => "Calage écran activé",
        (false, true) => "Calage écran coupé (reste actif avec le BFI)",
        (false, false) => "Calage écran coupé",
    };
    tracing::info!("vsync lock: {text}");
    text.to_owned()
}

/// The target phase in force, in µs.
fn target_us(lit: bool) -> i64 {
    let target = if lit { &LIT_TARGET_US } else { &TARGET_US };
    target.load(Ordering::Relaxed)
}

fn wanted() -> bool {
    ON.load(Ordering::Relaxed) || black_frame::armed()
}

/// Whether pictures and black alternate: insertion is on, and the stream is fast enough for it.
pub(super) fn alternating() -> bool {
    black_frame::armed() && (1..LIT_INTERVAL_NS).contains(&NOMINAL_NS.load(Ordering::Relaxed))
}

/// [`alternating`] for a stream of `hz`, before any of its pictures has told the rate.
pub fn alternates_at(hz: u32) -> bool {
    black_frame::armed() && hz > 0 && 1_000_000_000 / i64::from(hz) < LIT_INTERVAL_NS
}

/// When to feed a picture, and the slot it is for. They differ for a picture fed ahead of a slot it
/// was moved to.
#[derive(Clone, Copy)]
pub(super) struct Release {
    pub(super) feed: Instant,
    pub(super) slot: Instant,
    /// Not its own slot but a later one: it came too late, or behind a queue.
    pub(super) moved: bool,
}

pub(super) struct VsyncLock {
    slots: Slots,
    /// Whether the last picture had a slot, for the log.
    running: bool,
    /// Whether the slots are every other refresh.
    lit: bool,
    /// What the last picture's target was moved by, in µs.
    later_us: i64,
    weight: WeightHold,
}

impl VsyncLock {
    pub(super) fn new(refresh: Duration) -> Self {
        let lock = Self {
            slots: Slots::default(),
            running: false,
            lit: false,
            later_us: 0,
            weight: WeightHold::default(),
        };
        lock.set_refresh(refresh);
        NEW_STREAM.store(true, Ordering::Relaxed);
        READER.call_once(|| {
            let spawned = std::thread::Builder::new()
                .name("vsync-lock".to_owned())
                .spawn(read_forever);
            if let Err(e) = spawned {
                tracing::warn!("vsync lock: no reader thread: {e}");
            }
        });
        lock
    }

    /// The stream's interval changed, and the refresh it is measured against with it.
    pub(super) fn set_refresh(&self, refresh: Duration) {
        let nominal = i64::try_from(refresh.as_nanos()).unwrap_or(8_333_333).max(1);
        if NOMINAL_NS.swap(nominal, Ordering::Relaxed) != nominal {
            PERIOD_NS.store(nominal, Ordering::Relaxed);
        }
    }

    /// When to feed the picture of `bytes` stamped `pts_ns` that the network delivered at
    /// `received_ns` (Unix ns, 0 if unknown), when on. In the past for a picture that is late for its
    /// slot but still makes the refresh.
    pub(super) fn schedule(&mut self, pts_ns: u64, received_ns: u64, bytes: usize) -> Option<Release> {
        PICTURE_NS.store(monotonic_ns(), Ordering::Relaxed);
        let anchor = ANCHOR_NS.load(Ordering::Relaxed);
        let running = wanted() && anchor > 0;
        let lit = alternating();
        if running != self.running || lit != self.lit {
            self.running = running;
            self.lit = lit;
            self.slots = Slots::default();
            self.weight = WeightHold::default();
            tracing::info!(
                target_us = target_us(lit),
                "vsync lock: running={running} every_other={lit}"
            );
        }
        if !running {
            return None;
        }
        let period = PERIOD_NS.load(Ordering::Relaxed).max(1);
        let spaced = !lit && period < LIT_INTERVAL_NS && self.slots.spaced(period);
        self.later_us = if spaced { SPACED_LATER_US } else { 0 };
        let target = target_us(lit) + self.later_us;
        let point = anchor + target * 1000;
        let grid = if lit {
            Grid::lit(point, period)
        } else {
            Grid::every(point, period, MARGIN_NS.load(Ordering::Relaxed))
        };
        let (at, now) = (Instant::now(), monotonic_ns());
        let arrived = now - queued_ns(received_ns);
        let (slot, moved) = self.slots.next(now, arrived, i64::try_from(pts_ns).ok()?, grid);
        let lead = if lit && moved { period * LIT_LEAD / 100 } else { 0 };
        let wait = if spaced { self.weight.delay_ns(bytes, target) } else { 0 };
        Some(Release {
            feed: shifted(at, slot - lead + wait - now)?,
            slot: shifted(at, slot - now)?,
            moved,
        })
    }

    /// The grid point nearest `at`, or `at` itself while the grid is unknown.
    pub(super) fn nearest(&self, at: Instant) -> Instant {
        let anchor = ANCHOR_NS.load(Ordering::Relaxed);
        if anchor <= 0 {
            return at;
        }
        let period = PERIOD_NS.load(Ordering::Relaxed).max(1);
        let (from, now) = (Instant::now(), monotonic_ns());
        let ahead = i64::try_from(at.saturating_duration_since(from).as_nanos()).unwrap_or(0);
        let behind = i64::try_from(from.saturating_duration_since(at).as_nanos()).unwrap_or(0);
        let point = anchor + (target_us(self.lit) + self.later_us) * 1000;
        shifted(at, wrap(point - (now + ahead - behind), period)).unwrap_or(at)
    }

    /// The hold a picture on time gets, in µs, when on.
    pub(super) fn hold_us(&self) -> Option<u32> {
        self.running
            .then(|| u32::try_from(self.slots.hold_ns.max(0) / 1000).unwrap_or(0))
    }
}

/// `at` moved by `by_ns`, either way.
fn shifted(at: Instant, by_ns: i64) -> Option<Instant> {
    let by = Duration::from_nanos(by_ns.unsigned_abs());
    if by_ns >= 0 {
        at.checked_add(by)
    } else {
        at.checked_sub(by)
    }
}

/// How long ago `received_ns` was, on the wall clock. None at all if unknown or in the future, and
/// a second at most: a step of that clock must not pass for a wait.
fn queued_ns(received_ns: u64) -> i64 {
    if received_ns == 0 {
        return 0;
    }
    let received = std::time::UNIX_EPOCH + Duration::from_nanos(received_ns);
    let queued = received.elapsed().unwrap_or_default();
    i64::try_from(queued.as_nanos()).unwrap_or(i64::MAX).min(1_000_000_000)
}

/// Where slots may be, in ns.
#[derive(Clone, Copy)]
struct Grid {
    /// Any point of the refresh grid.
    point: i64,
    period: i64,
    /// From one possible slot to the next: a refresh, or two.
    step: i64,
    /// How late a picture may be for its slot before it takes the next.
    late: i64,
    /// What the hold's range is raised by for pictures far enough apart.
    margin: i64,
}

impl Grid {
    /// A slot at every refresh.
    fn every(point: i64, period: i64, margin: i64) -> Self {
        Self {
            point,
            period,
            step: period,
            late: period * LATE / 100,
            margin,
        }
    }

    /// A slot at every other refresh, the ones between left to black.
    fn lit(point: i64, period: i64) -> Self {
        Self {
            point,
            period,
            step: 2 * period,
            late: period * i64::from(LIT_LATE) / 100,
            margin: 0,
        }
    }
}

/// The release times, in plain numbers: `CLOCK_MONOTONIC` ns, but for the host's stamps.
#[derive(Default)]
struct Slots {
    /// Pictures the averages hold, up to [`SMOOTHING`].
    seen: i64,
    /// The smoothed arrival less the host's stamp: the transit time plus the clocks' offset.
    transit_ns: i64,
    /// From a picture's expected arrival to its slot.
    hold_ns: i64,
    /// The smoothed time between the host's stamps.
    spacing_ns: i64,
    /// The last picture's slot and host stamp.
    last: Option<(i64, i64)>,
    /// The slot the last picture went out for, which is a later one if it was late.
    fed: Option<i64>,
    /// Pictures in a row past [`RESTART_NS`].
    away: u32,
}

impl Slots {
    /// Whether pictures leave free steps between them.
    fn spaced(&self, step: i64) -> bool {
        self.spacing_ns * 100 >= step * SPACED
    }

    /// The slot of the picture stamped `pts` that came at `arrived` and is taken up `now`, and
    /// whether it is a later one than its own, which it was too late for.
    fn next(&mut self, now: i64, arrived: i64, pts: i64, grid: Grid) -> (i64, bool) {
        let Grid { period, step, .. } = grid;
        // The vsync stamps say nothing of which refreshes are the lit ones: the last slot does.
        let point = match self.last {
            Some((slot, _)) => slot + wrap(grid.point - slot, period),
            None => grid.point,
        };
        if let Some((_, stamp)) = self.last {
            // Capped: a still screen sends nothing for a while.
            let spacing = (pts - stamp).clamp(0, 4 * period);
            self.spacing_ns += (spacing - self.spacing_ns) / (self.seen + 1);
        }
        let margin = if self.spaced(period) { grid.margin } else { 0 };
        let off = (arrived - pts) - self.transit_ns;
        self.away = if off > RESTART_NS { self.away + 1 } else { 0 };
        if self.seen == 0 || off < -EARLY * period || self.away >= RESTART_RUN {
            self.seen = 0;
            self.away = 0;
            self.transit_ns = arrived - pts;
            self.hold_ns = (point - arrived - margin).rem_euclid(step) + margin;
            self.last = None;
        } else {
            self.transit_ns += off.clamp(-period, period) / (self.seen + 1);
        }
        self.seen = (self.seen + 1).min(SMOOTHING - 1);

        let expected = pts + self.transit_ns;
        let ideal = expected + self.hold_ns;
        let mut slot = match self.last {
            Some((slot, stamp)) => slot + steps(pts - stamp, self.spacing_ns, step) * step,
            None => ideal,
        };
        // Onto the grid, which moves a little with each vsync stamp.
        slot += wrap(point - slot, step);
        if (ideal - slot).abs() > step * CADENCE_SLACK / 100 {
            slot = ideal + wrap(point - ideal, step);
        }
        self.hold_ns += (slot - expected - self.hold_ns) / SMOOTHING;
        // The clocks drift apart: every few minutes the slots owe or gain one step.
        let shift = if self.hold_ns < margin - SLACK_NS {
            step
        } else if self.hold_ns > margin + step + SLACK_NS {
            -step
        } else {
            0
        };
        if shift != 0 {
            self.hold_ns += shift;
            slot += shift;
            tracing::info!(hold_us = self.hold_ns / 1000, "vsync lock: slots moved by one step");
        }
        self.last = Some((slot, pts));
        // Too late for its refresh: the next slot still ahead, or just gone.
        let late = now - slot - grid.late;
        let mut moved = late > 0;
        if moved {
            slot += (late / step + 1) * step;
        }
        // A queue: one picture a refresh catches up without losing any, if refreshes are free.
        if let Some(fed) = self.fed.filter(|_| self.spaced(step)) {
            if slot < fed + step / 2 {
                slot += (fed + step - slot + step / 2) / step * step;
                moved = true;
            }
        }
        self.fed = Some(slot);
        (slot, moved)
    }
}

/// How many steps after the last slot a picture stamped `apart` ns after the last one belongs.
///
/// The host captures on its own display's ticks, 4.17 ms at 240 Hz, and every few seconds a 60 fps
/// game slips one: 20.83 ms, two and a half refreshes, which would round to two or three at random.
/// A game that keeps to two or more steps a picture gets its usual number until a picture is well
/// off it.
fn steps(apart: i64, spacing: i64, step: i64) -> i64 {
    let nearest = |ns: i64| (ns + step / 2).div_euclid(step);
    let usual = nearest(spacing);
    let steady = usual >= 2 && (spacing - usual * step).abs() * 100 < step * STEADY;
    if steady && (apart - usual * step).abs() * 100 < step * CADENCE_SLACK {
        usual
    } else {
        nearest(apart)
    }
}

/// Tells a panel that stays off its nominal rate from one that is settling, and says so once.
#[derive(Default)]
struct RateWatch {
    /// The state last told.
    off: bool,
    /// Readings in a row that say otherwise.
    against: u32,
}

impl RateWatch {
    /// `Some(off)` when the panel's state has changed for good.
    fn read(&mut self, period: i64, nominal: i64) -> Option<bool> {
        let off = (period - nominal).abs() > nominal * RATE_SLACK_PPM / 1_000_000;
        if off == self.off {
            self.against = 0;
            return None;
        }
        self.against += 1;
        if self.against < RATE_READINGS {
            return None;
        }
        *self = Self { off, against: 0 };
        Some(off)
    }
}

/// The panel's rate in hundredths of a hertz. It runs near 120 Hz under a 60 Hz stream too.
fn panel_centihertz(period: i64, nominal: i64) -> i64 {
    let per_interval = ((nominal * 120 + 500_000_000) / 1_000_000_000).max(1);
    (100_000_000_000 * per_interval + period / 2) / period
}

/// The reader thread: the setting and a vsync stamp, once per [`POLL`].
fn read_forever() {
    let mut seen: Option<String> = None;
    // The stamp before this one, and the nominal period it was read under.
    let mut last: Option<(i64, i64)> = None;
    let mut watch = RateWatch::default();
    let mut turn = 0;
    loop {
        let content = std::fs::read_to_string(FILE).unwrap_or_default().trim().to_owned();
        if seen.as_deref() != Some(content.as_str()) {
            let (on, target, lit_target) = parse_setting(&content);
            tracing::info!(
                on,
                target_us = target,
                lit_target_us = lit_target,
                "vsync lock: setting read"
            );
            TARGET_US.store(target, Ordering::Relaxed);
            LIT_TARGET_US.store(lit_target, Ordering::Relaxed);
            ON.store(on, Ordering::Relaxed);
            seen = Some(content);
        }
        let least = std::fs::read_to_string(MARGIN_FILE).unwrap_or_default();
        let margin = parse_margin(&least);
        if MARGIN_NS.swap(margin, Ordering::Relaxed) != margin {
            tracing::info!(margin_us = margin / 1000, "vsync lock: margin read");
        }
        weight_hold::read_setting();
        let no_boost = std::path::Path::new(boost::OFF_FILE).exists();
        if boost::OFF.swap(no_boost, Ordering::Relaxed) != no_boost {
            tracing::info!(no_boost, "bitrate: boost setting read");
        }
        if NEW_STREAM.swap(false, Ordering::Relaxed) {
            watch = RateWatch::default();
            turn = 0;
        }
        // Not about vsync either, but this thread is the one that runs as long as there are streams.
        if turn == 0 {
            turn = PRIORITY_TURNS;
            crate::platform::webos::priority::raise_stream_threads();
        }
        turn -= 1;
        if let Some(stamp) = read_vsync() {
            ANCHOR_NS.store(stamp, Ordering::Relaxed);
            let nominal = NOMINAL_NS.load(Ordering::Relaxed).max(1);
            if let Some((from, _)) = last.filter(|&(_, under)| under == nominal) {
                if let Some(period) = measured_period(stamp - from, nominal) {
                    PERIOD_NS.store(period, Ordering::Relaxed);
                    judge_rate(&mut watch, period, nominal);
                }
            }
            last = Some((stamp, nominal));
        }
        std::thread::sleep(POLL);
    }
}

/// Leaves a notice when the panel, under a live stream, goes off its rate or comes back to it.
fn judge_rate(watch: &mut RateWatch, period: i64, nominal: i64) {
    if monotonic_ns() - PICTURE_NS.load(Ordering::Relaxed) > STREAM_IDLE_NS {
        watch.against = 0;
        return;
    }
    let Some(off) = watch.read(period, nominal) else {
        return;
    };
    let rate = panel_centihertz(period, nominal);
    let rate = format!("{},{:02} Hz", rate / 100, rate % 100);
    let text = if off {
        tracing::warn!("panel rate: {rate}, off its nominal rate");
        format!("Dalle à {rate} : saccades possibles")
    } else {
        tracing::info!("panel rate: {rate}, back to its nominal rate");
        format!("Dalle revenue à {rate}")
    };
    *NOTICE.lock().unwrap_or_else(PoisonError::into_inner) = Some(text);
}

/// The refresh period from the time between two stamps, one [`POLL`] apart. The panel is not at its
/// nominal rate: a C1 ran at 118.82 to 120.48 Hz, and could change during a stream; 0.2 % is 2 ms
/// of drift a second. `None` when the refreshes between the stamps cannot be counted for certain:
/// the span is short enough that a panel within the tolerance is less than half a refresh off.
fn measured_period(span: i64, nominal: i64) -> Option<i64> {
    if !(100_000_000..320_000_000).contains(&span) {
        return None;
    }
    let period = span / ((span + nominal / 2) / nominal);
    ((period - nominal).abs() < nominal * 12 / 1000).then_some(period)
}

/// What the hold's range is raised by for a least hold in µs: the range reaches [`SLACK_NS`] lower.
fn parse_margin(content: &str) -> i64 {
    match content.trim() {
        "off" => 0,
        text => text.parse::<i64>().unwrap_or(0).clamp(MARGIN_MIN_US, MARGIN_MAX_US) * 1000 + SLACK_NS,
    }
}

/// Whether the file's content is on, and its target phases in µs: without and with black frames.
fn parse_setting(content: &str) -> (bool, i64, i64) {
    let mut numbers = content
        .split_whitespace()
        .filter_map(|word| word.parse::<i64>().ok())
        .filter(|&us| us >= 0);
    let number = numbers.next();
    let on = number.is_some() && !content.starts_with("off");
    (
        on,
        number.unwrap_or(DEFAULT_TARGET_US),
        numbers.next().unwrap_or(DEFAULT_LIT_TARGET_US),
    )
}

/// The file's content for a setting: [`parse_setting`] backwards. The second phase is left out while
/// it is the default, so that a later version's default applies.
fn setting(on: bool, target: i64, lit_target: i64) -> String {
    let off = if on { "" } else { "off " };
    if lit_target == DEFAULT_LIT_TARGET_US {
        format!("{off}{target}")
    } else {
        format!("{off}{target} {lit_target}")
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

    const REFRESH: i64 = 8_333_333;

    #[test]
    fn wraps_into_half_a_period() {
        assert_eq!(wrap(1, 10), 1);
        assert_eq!(wrap(6, 10), -4);
        assert_eq!(wrap(-6, 10), 4);
        assert_eq!(wrap(5, 10), 5);
    }

    #[test]
    fn reads_the_setting() {
        const LIT: i64 = DEFAULT_LIT_TARGET_US;
        assert_eq!(parse_setting("2900"), (true, 2900, LIT));
        assert_eq!(parse_setting("2900 5000"), (true, 2900, 5000));
        assert_eq!(parse_setting("off 2600"), (false, 2600, LIT));
        assert_eq!(parse_setting("off 2600 5000"), (false, 2600, 5000));
        assert_eq!(parse_setting("off"), (false, DEFAULT_TARGET_US, LIT));
        assert_eq!(parse_setting(""), (false, DEFAULT_TARGET_US, LIT));
        assert_eq!(parse_setting("-5"), (false, DEFAULT_TARGET_US, LIT));
        for kept in ["2900", "2900 5000", "off 2600", "off 2600 5000"] {
            let (on, target, lit) = parse_setting(kept);
            assert_eq!(setting(on, target, lit), kept);
        }
    }

    #[test]
    fn reads_the_margin() {
        assert_eq!(parse_margin("off\n"), 0);
        assert_eq!(parse_margin(""), 1_000_000);
        assert_eq!(parse_margin("0"), 1_000_000);
        assert_eq!(parse_margin("-2000"), -1_000_000);
        assert_eq!(parse_margin("-90000"), -3_000_000);
        assert_eq!(parse_margin("3000\n"), 4_000_000);
        assert_eq!(parse_margin("90000"), 7_000_000);
    }

    #[test]
    fn measures_a_panel_off_its_nominal_rate() {
        // 32 refreshes at 120.230 Hz, then 16 double ones at 119.408 Hz under a 60 Hz stream.
        assert_eq!(measured_period(32 * 8_317_392, REFRESH), Some(8_317_392));
        assert_eq!(measured_period(16 * 16_749_296, 16_666_666), Some(16_749_296));
        // The slowest seen: 118.82 Hz.
        assert_eq!(measured_period(32 * 8_416_091, REFRESH), Some(8_416_091));
        // Half a period too many: not a whole count.
        assert_eq!(measured_period(16 * 16_666_666 + REFRESH, 16_666_666), None);
        // Too far apart to count.
        assert_eq!(measured_period(1_000_000_000, REFRESH), None);
    }

    /// Arrivals 3 ms either side of a refresh boundary still go out exactly two refreshes apart.
    #[test]
    fn tells_a_panel_off_its_rate_once_and_only_when_it_lasts() {
        let mut watch = RateWatch::default();
        let mut told = |period: i64, readings: u32| -> Vec<bool> {
            (0..readings).filter_map(|_| watch.read(period, REFRESH)).collect()
        };
        // 120.12 Hz, which a stream often starts at, is near enough.
        assert!(told(8_325_000, 200).is_empty());
        // Off, but settled before the time is up.
        assert!(told(8_416_091, 39).is_empty());
        assert!(told(REFRESH, 1).is_empty());
        assert_eq!(told(8_416_091, 200), [true]);
        assert_eq!(told(REFRESH, 200), [false]);
    }

    #[test]
    fn gives_the_panel_rate_under_both_streams() {
        assert_eq!(panel_centihertz(8_416_091, REFRESH), 11_882);
        assert_eq!(panel_centihertz(16_832_182, 16_666_666), 11_882);
        assert_eq!(panel_centihertz(REFRESH, REFRESH), 12_000);
    }

    #[test]
    fn jittered_pictures_get_evenly_spaced_slots() {
        let jitter = [0, 2_500_000, -1_500_000, 3_000_000, -3_000_000, 1_000_000, -2_000_000];
        for phase in 0..8 {
            let mut slots = Slots::default();
            let mut last = None;
            for i in 0..600_i64 {
                let pts = i * 2 * REFRESH;
                let now = pts + 50_000_000 + phase * 1_000_000 + jitter[i as usize % jitter.len()];
                let (slot, _) = slots.next(now, now, pts, Grid::every(2_900_000, REFRESH, 0));
                assert_eq!((slot - 2_900_000).rem_euclid(REFRESH), 0);
                // The averages have filled.
                if i > 200 {
                    assert_eq!(slot - last.unwrap_or(slot), 2 * REFRESH, "phase {phase}, picture {i}");
                }
                last = Some(slot);
            }
        }
    }

    /// 60 fps on a panel at 118.82 Hz: a refresh must go about once a second, each time as one short
    /// picture, not as a run of long and short ones.
    #[test]
    fn a_slow_panel_costs_single_short_pictures() {
        let period = 8_416_091;
        let jitter = [0, 1_500_000, -1_000_000, 2_000_000, -2_000_000, 500_000, -1_500_000];
        let mut slots = Slots::default();
        let mut last = None;
        let (mut short, mut long) = (0, 0);
        for i in 0..1_200_i64 {
            let pts = i * 50_000_000 / 3;
            let now = pts + 50_000_000 + jitter[i as usize % jitter.len()];
            let (slot, _) = slots.next(now, now, pts, Grid::every(0, period, 0));
            if let Some(last) = last.filter(|_| i > 200) {
                match (slot - last) / period {
                    1 => short += 1,
                    2 => {}
                    _ => long += 1,
                }
            }
            last = Some(slot);
        }
        assert_eq!(long, 0);
        assert!((17..=22).contains(&short), "{short} short pictures");
    }

    /// The clocks drift 200 µs a second, so the hold goes through its whole range several times.
    /// Pictures two refreshes apart keep their margin; ones a refresh apart never wait for more.
    #[test]
    fn spaced_pictures_keep_a_margin() {
        let asked = parse_margin("3000");
        for (apart, margin, least, most) in [
            (2, asked, 2_900_000, 13_500_000),
            (2, 0, -1_100_000, 9_500_000),
            (2, parse_margin("-2000"), -2_100_000, 8_500_000),
            (1, asked, -1_100_000, 9_500_000),
        ] {
            let mut slots = Slots::default();
            for i in 0..40_000_i64 {
                let pts = i * apart * REFRESH;
                let now = pts + 50_000_000 + pts / 5_000;
                slots.next(now, now, pts, Grid::every(0, REFRESH, margin));
                if i > 200 {
                    let hold = slots.hold_ns;
                    assert!((least..=most).contains(&hold), "{apart} apart, picture {i}: {hold}");
                }
            }
        }
    }

    #[test]
    fn a_steady_game_keeps_its_usual_steps() {
        let half = REFRESH * 5 / 2;
        // 60 fps: a capture tick late, a hair either side of the midpoint.
        assert_eq!(steps(half - 50_000, 16_640_000, REFRESH), 2);
        assert_eq!(steps(half + 50_000, 16_640_000, REFRESH), 2);
        // A tick early, then a picture missed for good.
        assert_eq!(steps(12_450_000, 16_640_000, REFRESH), 2);
        assert_eq!(steps(25_000_000, 16_640_000, REFRESH), 3);
        assert_eq!(steps(33_333_333, 16_640_000, REFRESH), 4);
        // Not steady at two, or at a step a picture: the nearest.
        assert_eq!(steps(half + 50_000, 18_200_000, REFRESH), 3);
        assert_eq!(steps(12_550_000, REFRESH, REFRESH), 2);
    }

    /// A 60 fps game captured on ticks of 240.3 Hz, on a panel at 120.0107 Hz: only the panel's own
    /// drift moves a slot, and a picture a tick late still finds its slot ahead or just gone.
    #[test]
    fn capture_ticks_do_not_move_the_slots() {
        let (tick, period) = (4_161_292, 8_332_590);
        let mut slots = Slots::default();
        let mut last = None;
        let mut uneven = 0;
        for i in 0..18_000_i64 {
            let stamp = (i * 50_000_000 / 3).div_euclid(tick) * tick + i % 7 * 30_000 - 90_000;
            let now = stamp + 50_000_000;
            let grid = Grid::every(0, period, parse_margin(""));
            let (slot, moved) = slots.next(now, now, stamp, grid);
            if i > 600 {
                assert!(!moved, "picture {i}");
                assert!(now - slot < 2_300_000, "picture {i}: {} late", now - slot);
                uneven += i32::from(slot - last.unwrap_or(slot) != 2 * period);
            }
            last = Some(slot);
        }
        // Five minutes: a refresh every minute and a half.
        assert!(uneven <= 5, "{uneven} uneven pictures");
    }

    #[test]
    fn a_picture_too_late_for_its_refresh_takes_the_next_slot() {
        let grid = Grid::every(0, REFRESH, 0);
        let mut slots = Slots::default();
        for i in 0..100_i64 {
            slots.next(i * 2 * REFRESH, i * 2 * REFRESH, i * 2 * REFRESH, grid);
        }
        let due = 100 * 2 * REFRESH;
        assert_eq!(slots.next(due + 3_000_000, due + 3_000_000, due, grid), (due, false));
        let due = 101 * 2 * REFRESH;
        assert_eq!(
            slots.next(due + 8_000_000, due + 8_000_000, due, grid),
            (due + REFRESH, true)
        );
    }

    /// The network goes quiet and its pictures then come at once. Taken up one after the other, as
    /// the video thread does, they must be caught up with within half a second, for good.
    #[test]
    fn a_stall_leaves_no_delay_behind() {
        for (step, gap, lit) in [(1, 2, false), (1, 1, false), (2, 2, true)] {
            for stall in [50_000_000, 102_000_000, 150_000_000, 300_000_000] {
                for phase in 0..6 {
                    let grid = if lit {
                        Grid::lit(0, REFRESH)
                    } else {
                        Grid::every(0, REFRESH, 0)
                    };
                    let from = 10_000_000_000 + phase * 2_800_000;
                    let mut slots = Slots::default();
                    let mut free = 0;
                    let mut before = 0;
                    for i in 0..15_000_000_000 / (gap * REFRESH) {
                        let pts = i * gap * REFRESH;
                        let sent = pts + 20_000_000;
                        let stalled = (from..from + stall).contains(&sent);
                        let arrived = if stalled { from + stall } else { sent };
                        let now = arrived.max(free);
                        let (slot, _) = slots.next(now, arrived, pts, grid);
                        free = now.max(slot);
                        if sent < from {
                            before = free - pts;
                        } else if sent > from + stall + 500_000_000 {
                            let delay = free - pts - before;
                            assert!(delay <= step * REFRESH / 2, "stall {stall}, picture {i}: {delay}");
                        }
                    }
                }
            }
        }
    }

    /// A game at half the panel's rate leaves refreshes free: no two pictures share one.
    #[test]
    fn a_queue_goes_out_one_picture_a_refresh() {
        let grid = Grid::every(0, REFRESH, 0);
        let mut slots = Slots::default();
        for i in 0..100_i64 {
            let at = i * 2 * REFRESH;
            slots.next(at, at, at, grid);
        }
        // Six pictures, all there when the last one is due.
        let arrived = 105 * 2 * REFRESH;
        let mut now = arrived;
        for i in 0..6_i64 {
            let (slot, _) = slots.next(now, arrived, (100 + i) * 2 * REFRESH, grid);
            assert_eq!(slot, arrived + i * REFRESH);
            now = slot;
        }
    }

    /// Black-frame insertion: whatever is late, and whichever refresh the vsync stamp is of, slots
    /// stay an even number of refreshes apart.
    #[test]
    fn lit_slots_never_change_sides() {
        let period = 8_333_000;
        let mut slots = Slots::default();
        let mut first = None;
        let mut moved = 0;
        for i in 0..6_000_i64 {
            let pts = i * 50_000_000 / 3;
            let late = if i % 60 == 30 { i % 25 * 1_000_000 } else { 0 };
            let now = pts + 50_000_000 + i % 7 * 500_000 + late;
            // A stamp of either parity.
            let grid = Grid::lit((i / 15) * 31 * period, period);
            let (slot, late) = slots.next(now, now, pts, grid);
            moved += i32::from(late);
            let first = *first.get_or_insert(slot);
            assert_eq!((slot - first).rem_euclid(2 * period), 0, "picture {i}");
        }
        assert!(moved > 0);
    }
}
