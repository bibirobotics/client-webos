//! Bench: black-frame insertion, for motion clarity on a panel whose own (OLED Motion Pro) is
//! offered to HDMI inputs only. While on, the video thread feeds a black picture one stream
//! interval after each picture the host sent, unless the next one arrives first — see
//! `session::stage::black_frame`. A 60 fps game on a 120 Hz stream then shows each picture
//! for one refresh and black for the next. Nothing extra crosses the network. The vsync lock
//! (`session::stage::vsync_lock`) runs with it, so both are fed on the panel's refresh grid.
//!
//! - The pad chord Create/Back + L3 + RB turns it on and off.
//! - A `bfi` file in the app directory does too: `0` is off, any other number on. It is read
//!   twice a second when its content changes, and the chord rewrites it, so the setting survives
//!   a relaunch and `ssh` to the TV is a remote control.
//!
//! Costs while on: the picture is half as bright, and the decoder takes twice the pictures.
//! Off, nothing changes.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crate::session::BLACK_FRAMES;

const FILE: &str = "/media/developer/apps/usr/palm/applications/io.unom.punktfunk.client-webos/bfi";
const POLL: Duration = Duration::from_millis(500);

pub(super) struct Bfi {
    on: bool,
    polled: Option<Instant>,
    /// The file's content when last read, so a change is noticed once.
    seen: Option<String>,
}

impl Bfi {
    pub(super) fn new() -> Self {
        let mut bfi = Self {
            on: false,
            polled: None,
            seen: None,
        };
        let _ = bfi.poll();
        bfi.apply();
        bfi
    }

    /// The pad chord: on or off, written to the file. Returns the toast.
    pub(super) fn cycle(&mut self) -> String {
        self.on = !self.on;
        let content = if self.on { "100" } else { "0" };
        if let Err(e) = std::fs::write(FILE, content) {
            tracing::warn!("bfi: could not save the setting: {e}");
        }
        self.seen = Some(content.to_owned());
        self.apply();
        self.announce()
    }

    /// Reads the file if its content changed since the last look. Returns a toast on a change.
    pub(super) fn poll(&mut self) -> Option<String> {
        if self.polled.is_some_and(|t| t.elapsed() < POLL) {
            return None;
        }
        self.polled = Some(Instant::now());
        let content = std::fs::read_to_string(FILE).ok()?.trim().to_owned();
        if self.seen.as_deref() == Some(content.as_str()) {
            return None;
        }
        let on = content
            .split_whitespace()
            .next()
            .and_then(|v| v.parse::<u32>().ok())
            .is_some_and(|v| v > 0);
        self.seen = Some(content);
        if on == self.on {
            return None;
        }
        self.on = on;
        self.apply();
        Some(self.announce())
    }

    fn apply(&self) {
        BLACK_FRAMES.store(self.on, Ordering::Relaxed);
    }

    fn announce(&self) -> String {
        let text = if self.on { "BFI activé" } else { "BFI coupé" };
        tracing::info!("bfi: {text}");
        text.to_owned()
    }
}
