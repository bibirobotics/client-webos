//! Bench: black-frame insertion drawn by the client, for motion clarity on a panel whose own
//! (OLED Motion Pro) is not offered to apps. While on, the overlay plane above the video is
//! swapped on every refresh, alternating fully transparent (the picture shows) and black at the
//! chosen opacity (the picture is hidden or dimmed). A 60 fps game on a 120 Hz stream then shows
//! each picture for one refresh and black for the next.
//!
//! - The pad chord Create/Back + L3 + RB cycles the level: off, 50 %, 75 %, 100 %.
//! - A `bfi` file in the app directory sets it too: `<percent 0-100> [phase 0|1]`. It is read
//!   twice a second when its content changes, and the chord rewrites it, so the level survives a
//!   relaunch and `ssh` to the TV is a remote control. `phase 1` swaps which refresh is black.
//!
//! Costs while on: the overlay swap blocks on the panel's refresh, on the thread forwarding
//! input, so input is polled once a refresh instead of every 2 ms; and the picture is dimmer by
//! the share of black. Off, nothing changes.

use std::time::{Duration, Instant};

use skia_safe::Color4f;

const FILE: &str = "/media/developer/apps/usr/palm/applications/io.unom.punktfunk.client-webos/bfi";
const STEPS: [u8; 4] = [0, 50, 75, 100];
const POLL: Duration = Duration::from_millis(500);

pub(super) struct Bfi {
    /// Black opacity in percent; `0` is off.
    level: u8,
    /// Swaps which refresh is black.
    phase: bool,
    /// Whether the next swap is the black one (before `phase`).
    black_next: bool,
    polled: Option<Instant>,
    /// The file's content when last read, so a change is noticed once.
    seen: Option<String>,
}

impl Bfi {
    pub(super) fn new() -> Self {
        let mut bfi = Self {
            level: 0,
            phase: false,
            black_next: false,
            polled: None,
            seen: None,
        };
        let _ = bfi.poll();
        bfi
    }

    /// Whether frames are being inserted.
    pub(super) fn active(&self) -> bool {
        self.level > 0
    }

    /// The pad chord: the next level, written to the file. Returns the toast.
    pub(super) fn cycle(&mut self) -> String {
        self.level = STEPS.iter().copied().find(|&s| s > self.level).unwrap_or(0);
        let content = format!("{} {}", self.level, u8::from(self.phase));
        if let Err(e) = std::fs::write(FILE, &content) {
            tracing::warn!("bfi: could not save the level: {e}");
        }
        self.seen = Some(content);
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
        self.seen = Some(content.clone());
        let mut parts = content.split_whitespace();
        let level = parts.next().and_then(|v| v.parse::<u8>().ok()).unwrap_or(0).min(100);
        let phase = parts.next() == Some("1");
        if level == self.level && phase == self.phase {
            return None;
        }
        self.level = level;
        self.phase = phase;
        Some(self.announce())
    }

    /// This swap's clear colour: transparent, or black at the level's opacity.
    pub(super) fn next_clear(&mut self) -> Color4f {
        let black = self.black_next != self.phase;
        self.black_next = !self.black_next;
        if black {
            Color4f::new(0.0, 0.0, 0.0, f32::from(self.level) / 100.0)
        } else {
            super::overlay::TRANSPARENT
        }
    }

    fn announce(&self) -> String {
        let text = if self.level == 0 {
            "BFI coupé".to_owned()
        } else {
            format!("BFI {} % (phase {})", self.level, u8::from(self.phase))
        };
        tracing::info!("bfi: {text}");
        text
    }
}
