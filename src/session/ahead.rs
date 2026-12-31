//! Asking the host for a stream a hertz faster than the game it carries.
//!
//! The host spaces the pictures it takes by the stream's rate. A game at exactly that rate can never
//! make up for a late picture: each one after it waits as long, for good. On a C1 with a 60 fps game on
//! a 60 Hz stream that wait grew to 15 ms, and it was next to nothing on a 120 Hz stream. A stream at 61
//! lets the wait drain in a second. It carries no more pictures, since the game still makes 60.
//!
//! The session is dialled at the plain rate and moved, as for a game held at 60 on a 120 Hz stream: the
//! host announces the dialled one, and its RTSS plugin caps games there. A fraction would not do, as a
//! Windows host rounds it off. Everything on this side goes on counting in the plain rate
//! ([`plain_hz`]), which is the game's and the panel's.
//!
//! A `stream_ahead` file in the app directory that says `off` keeps the plain rate.

const FILE: &str = "/media/developer/apps/usr/palm/applications/io.unom.punktfunk.client-webos/stream_ahead";

/// The rate to move a stream dialled at `hz` to, unless the setting says not to.
pub(super) fn then_hz(hz: u32) -> Option<u32> {
    let off = std::fs::read_to_string(FILE).is_ok_and(|content| content.trim() == "off");
    if off {
        tracing::info!("stream rate: kept at {hz} Hz");
        return None;
    }
    ahead_hz(hz)
}

fn ahead_hz(hz: u32) -> Option<u32> {
    matches!(hz, 60 | 120).then_some(hz + 1)
}

/// The rate of the game and the panel on a stream of `hz`.
pub fn plain_hz(hz: u32) -> u32 {
    match hz {
        61 | 121 => hz - 1,
        _ => hz,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stream_moved_ahead_still_counts_in_the_plain_rate() {
        for hz in [60, 120] {
            assert_eq!(ahead_hz(hz).map(plain_hz), Some(hz));
        }
        for hz in [30, 59, 90, 144] {
            assert_eq!((ahead_hz(hz), plain_hz(hz)), (None, hz));
        }
    }
}
