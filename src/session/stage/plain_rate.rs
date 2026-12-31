//! Writes the game's rate into the stream's header, where [`crate::session::ahead`] runs the stream a
//! hertz faster.
//!
//! The TV takes the picture rate from the SPS and shows by it. On a C1 with 60 pictures a second under a
//! header that said 61, NDL's queue went through a cycle of one second and lost two pictures in each.

use super::poc_bridge::{escape, unescape};
use crate::session::ahead::plain_hz;

const SPS_NUT: u8 = 33;
/// An encoder's `vui_num_units_in_tick` and `vui_time_scale`: one tick a picture.
const TIMING_BITS: usize = 64;

/// The AU with the plain rate in its SPS, or `None` where it holds no SPS or one that needs no change.
pub(super) fn at_plain_rate(au: &[u8]) -> Option<Vec<u8>> {
    let mut starts = au.windows(3).enumerate().filter(|(_, w)| *w == [0, 0, 1]);
    // Parameter sets come first; the slices after them are most of the AU.
    let start = loop {
        let at = starts.next()?.0 + 3;
        match (au.get(at)? >> 1) & 0x3f {
            SPS_NUT => break at,
            0..=31 => return None,
            _ => {}
        }
    };
    let end = starts.next().map_or(au.len(), |(at, _)| at);
    let mut rbsp = unescape(&au[start..end]);
    if !write_plain_rate(&mut rbsp) {
        return None;
    }
    let mut out = Vec::with_capacity(au.len() + 1);
    out.extend_from_slice(&au[..start]);
    escape(&rbsp, &mut out);
    out.extend_from_slice(&au[end..]);
    Some(out)
}

/// Looks for the timing by its value: 64 fixed bits, which nothing else in an SPS holds.
fn write_plain_rate(rbsp: &mut [u8]) -> bool {
    let bits = rbsp.len() * 8;
    let mut window = 0u64;
    for at in 0..bits {
        window = (window << 1) | u64::from((rbsp[at / 8] >> (7 - at % 8)) & 1);
        if at + 1 < TIMING_BITS || window >> 32 != 1 {
            continue;
        }
        let rate = window as u32;
        // One hertz off an odd rate clears its last bit.
        if plain_hz(rate) != rate {
            rbsp[at / 8] &= !(1 << (7 - at % 8));
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host's SPS at 120 Hz, as fed on a C1. Its rate is the byte before the last.
    const SPS: [u8; 50] = [
        0x42, 0x01, 0x01, 0x22, 0x20, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x9c,
        0xa0, 0x01, 0xe0, 0x20, 0x02, 0x20, 0x7c, 0x4b, 0x65, 0x9b, 0x4a, 0x42, 0x11, 0x93, 0xf6, 0x60, 0x2d, 0x42,
        0x44, 0x02, 0x41, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00, 0x78, 0x08,
    ];

    fn au(rate: u8) -> Vec<u8> {
        let mut sps = SPS;
        sps[48] = rate;
        let mut au = vec![0, 0, 0, 1, 0x40, 0x01, 0x0c, 0, 0, 0, 1];
        au.extend_from_slice(&sps);
        au.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0xaf]);
        au
    }

    #[test]
    fn the_header_says_the_games_rate() {
        for (ahead, plain) in [(61, 60), (121, 120)] {
            assert_eq!(at_plain_rate(&au(ahead)), Some(au(plain)));
            assert_eq!(at_plain_rate(&au(plain)), None);
        }
        assert_eq!(at_plain_rate(&[0, 0, 0, 1, 0x02, 0x01, 0xd0]), None, "a picture alone");
    }
}
