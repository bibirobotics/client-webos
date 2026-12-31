//! Bench: a light picture waits so that it is shown on the same refresh as a heavy one.
//!
//! Under the latency intent NDL shows a picture at the first refresh after it is decoded, and a
//! light picture decodes faster. Fed at the same phase of the refresh grid (`vsync_lock`), a 60 fps
//! game's light pictures are shown a refresh before its heavy ones would be, and where the two mix
//! the game judders though every feed is on time. Filming a C1 while recording 1,276 feeds put the
//! phase where a picture makes the earlier refresh 4.7 ms after the graphics vsync for one of 150 kB,
//! and 1.68 ms later for each 50 kB less, within 0.44 ms.
//!
//! So a picture is fed [`MARGIN_US`] past that phase for its own size, if the target phase is not
//! already. The heaviest hardly wait, and light ones give up the refresh they were ahead. Where all are
//! light there is nothing to match and they keep it: the wait stops after [`LIGHT_RUN`] of them, and
//! starts again with the first heavier one.
//!
//! A `vsync_weight` file in the app directory changes that: `off`, or `always` to wait among light
//! pictures only as well. A number is the margin to use in place of [`MARGIN_US`], in µs. It is read with
//! `vsync_phase`.

use std::sync::atomic::{AtomicI64, AtomicU8, Ordering};

const FILE: &str = "/media/developer/apps/usr/palm/applications/io.unom.punktfunk.client-webos/vsync_weight";
/// The phase a picture of [`PIVOT_BYTES`] must be past, in µs after the graphics vsync.
const PIVOT_US: i64 = 4_700;
const PIVOT_BYTES: i64 = 150_000;
/// How much later that phase is, in µs, for each 50 kB less.
const SLOPE_US: i64 = 1_680;
/// How far past its phase a picture is fed. In a simulated replay of that film's
/// feeds, a picture changed refresh 6.4 times a second without the wait, 1.1 at 2 ms, 0.2 at 3.
const MARGIN_US: i64 = 3_000;
/// The longest wait: short of a refresh at 120 Hz.
const MOST_US: i64 = 7_500;
/// A picture this far short of its phase is shown a refresh early for certain.
const CERTAIN_US: i64 = 1_000;
/// Light pictures in a row before they stop waiting: five seconds of a 60 fps game.
const LIGHT_RUN: u32 = 300;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Auto,
    Always,
    Off,
}

impl Mode {
    fn parse(content: &str) -> Self {
        match content.trim() {
            "off" => Self::Off,
            "always" => Self::Always,
            _ => Self::Auto,
        }
    }
}

static MODE: AtomicU8 = AtomicU8::new(Mode::Auto as u8);
static MARGIN: AtomicI64 = AtomicI64::new(MARGIN_US);

/// The margin the file names, or the default.
fn margin(content: &str) -> i64 {
    content.trim().parse().map_or(MARGIN_US, |us: i64| us.clamp(0, MOST_US))
}

/// Reads the file again.
pub(super) fn read_setting() {
    let content = std::fs::read_to_string(FILE).unwrap_or_default();
    let (mode, margin_us) = (Mode::parse(&content), margin(&content));
    let was = MODE.swap(mode as u8, Ordering::Relaxed);
    if MARGIN.swap(margin_us, Ordering::Relaxed) != margin_us || was != mode as u8 {
        tracing::info!(?mode, margin_us, "weight hold: setting read");
    }
}

fn mode() -> Mode {
    match MODE.load(Ordering::Relaxed) {
        m if m == Mode::Off as u8 => Mode::Off,
        m if m == Mode::Always as u8 => Mode::Always,
        _ => Mode::Auto,
    }
}

/// The phase past which a picture of `bytes` is shown with the heavy ones.
fn phase_us(bytes: usize) -> i64 {
    let bytes = i64::try_from(bytes).unwrap_or(i64::MAX).min(1_000_000);
    PIVOT_US + (PIVOT_BYTES - bytes) * SLOPE_US / 50_000
}

#[derive(Default)]
pub(super) struct WeightHold {
    /// Light pictures in a row, up to [`LIGHT_RUN`].
    light: u32,
}

impl WeightHold {
    /// How long past the target phase to feed a picture of `bytes`, in ns.
    pub(super) fn delay_ns(&mut self, bytes: usize, target_us: i64) -> i64 {
        self.delay_us(bytes, target_us, mode(), MARGIN.load(Ordering::Relaxed)) * 1000
    }

    fn delay_us(&mut self, bytes: usize, target_us: i64, mode: Mode, margin_us: i64) -> i64 {
        let short = phase_us(bytes) - target_us;
        let was = self.light;
        self.light = if short > CERTAIN_US {
            (was + 1).min(LIGHT_RUN)
        } else {
            0
        };
        let free = self.light == LIGHT_RUN;
        if mode == Mode::Auto && free != (was == LIGHT_RUN) {
            tracing::info!(waiting = !free, bytes, "weight hold");
        }
        if mode == Mode::Off || (mode == Mode::Auto && free) {
            return 0;
        }
        (short + margin_us).clamp(0, MOST_US)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TARGET: i64 = 4_500;

    #[test]
    fn reads_the_setting() {
        assert_eq!(Mode::parse(""), Mode::Auto);
        assert_eq!(Mode::parse("off\n"), Mode::Off);
        assert_eq!(Mode::parse(" always"), Mode::Always);
        assert_eq!(Mode::parse("rubbish"), Mode::Auto);
    }

    #[test]
    fn a_number_is_the_margin() {
        assert_eq!(Mode::parse("2000\n"), Mode::Auto);
        assert_eq!(margin("2000\n"), 2_000);
        assert_eq!(margin("-5"), 0);
        assert_eq!(margin("off"), MARGIN_US);
        assert_eq!(margin(""), MARGIN_US);
        let mut hold = WeightHold::default();
        assert_eq!(hold.delay_us(150_000, TARGET, Mode::Auto, 2_000), 2_200);
    }

    #[test]
    fn lighter_pictures_wait_longer_and_the_heaviest_hardly() {
        let mut hold = WeightHold::default();
        let mut wait = |bytes: usize| hold.delay_us(bytes, TARGET, Mode::Auto, MARGIN_US);
        assert_eq!(wait(230_000), 512);
        assert_eq!(wait(150_000), 3_200);
        assert_eq!(wait(100_000), 4_880);
        assert_eq!(wait(30_000), 7_232);
        assert_eq!(wait(0), MOST_US);
        assert_eq!(wait(usize::MAX), 0);
        // A later target has done part of the waiting.
        assert_eq!(
            wait(100_000) - hold.delay_us(100_000, TARGET + 2_000, Mode::Auto, MARGIN_US),
            2_000
        );
        assert_eq!(hold.delay_us(0, 0, Mode::Auto, MARGIN_US), MOST_US);
    }

    #[test]
    fn a_light_scene_stops_waiting_until_a_heavier_picture() {
        let mut hold = WeightHold::default();
        for i in 1..LIGHT_RUN {
            assert!(hold.delay_us(60_000, TARGET, Mode::Auto, MARGIN_US) > 0, "picture {i}");
        }
        assert_eq!(hold.delay_us(60_000, TARGET, Mode::Auto, MARGIN_US), 0);
        assert_eq!(hold.delay_us(60_000, TARGET, Mode::Auto, MARGIN_US), 0);
        assert!(hold.delay_us(60_000, TARGET, Mode::Always, MARGIN_US) > 0);
        assert_eq!(hold.delay_us(60_000, TARGET, Mode::Off, MARGIN_US), 0);
        assert!(hold.delay_us(150_000, TARGET, Mode::Auto, MARGIN_US) > 0);
        assert!(hold.delay_us(60_000, TARGET, Mode::Auto, MARGIN_US) > 0);
    }
}
