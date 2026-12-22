//! Bench: black pictures made by the client and fed to the decoder between the host's own, for
//! black-frame insertion at the panel's rate. A 60 fps game on a 120 Hz stream then shows each
//! picture for one refresh and black for the next, the way a panel's own BFI does over HDMI —
//! which webOS does not offer to apps, and which the overlay plane cannot do (it composites at
//! 60 Hz whatever the video runs at). Nothing extra crosses the network.
//!
//! The picture is a `TRAIL_N` (a non-reference picture, so the POC the next picture derives from
//! is unchanged) with one intra slice, written here bit by bit rather than encoded:
//!
//! - every CTU is one 32×32 intra CU, planar, with no residual — it predicts from its neighbours,
//!   so once one block is black every later one is too;
//! - the first CU alone carries one DC coefficient, which takes its prediction from the
//!   mid-grey every picture starts from to video black;
//! - its POC sits just under half the lsb range past the picture before it: unique while it is
//!   held, and it leaves the next picture's POC derived right whether the decoder counts from the
//!   last reference picture (the standard) or from the last picture fed;
//! - its reference picture set keeps every picture the one before it kept, plus that one, so
//!   the next picture finds all of its references.
//!
//! While the host sends nothing (it does not resend a still scene), black alternates with a copy
//! of the last picture: a P slice whose CUs are all skipped on it, which decodes to it bit for bit.
//!
//! The parameter sets are the host's own, read as they pass. A shape this does not write (tiles,
//! WPP, a CTB other than 32, scaling lists, a high-bit-depth range profile…) yields no picture,
//! and the stream plays as before.

use std::sync::atomic::{AtomicBool, Ordering};

/// Bench switch, set from the UI thread (`runtime::stream::bfi`), read on the video thread.
pub static BLACK_FRAMES: AtomicBool = AtomicBool::new(false);

/// Whether black pictures are wanted.
pub fn armed() -> bool {
    BLACK_FRAMES.load(Ordering::Relaxed)
}

/// `rangeTabLps` (H.265 table 9-52), by `pStateIdx` then `(ivlCurrRange >> 6) & 3`.
const RANGE_LPS: [[u8; 4]; 64] = [
    [128, 176, 208, 240],
    [128, 167, 197, 227],
    [128, 158, 187, 216],
    [123, 150, 178, 205],
    [116, 142, 169, 195],
    [111, 135, 160, 185],
    [105, 128, 152, 175],
    [100, 122, 144, 166],
    [95, 116, 137, 158],
    [90, 110, 130, 150],
    [85, 104, 123, 142],
    [81, 99, 117, 135],
    [77, 94, 111, 128],
    [73, 89, 105, 122],
    [69, 85, 100, 116],
    [66, 80, 95, 110],
    [62, 76, 90, 104],
    [59, 72, 86, 99],
    [56, 69, 81, 94],
    [53, 65, 77, 89],
    [51, 62, 73, 85],
    [48, 59, 69, 80],
    [46, 56, 66, 76],
    [43, 53, 63, 72],
    [41, 50, 59, 69],
    [39, 48, 56, 65],
    [37, 45, 54, 62],
    [35, 43, 51, 59],
    [33, 41, 48, 56],
    [32, 39, 46, 53],
    [30, 37, 43, 50],
    [29, 35, 41, 48],
    [27, 33, 39, 45],
    [26, 31, 37, 43],
    [24, 30, 35, 41],
    [23, 28, 33, 39],
    [22, 27, 32, 37],
    [21, 26, 30, 35],
    [20, 24, 29, 33],
    [19, 23, 27, 31],
    [18, 22, 26, 30],
    [17, 21, 25, 28],
    [16, 20, 23, 27],
    [15, 19, 22, 25],
    [14, 18, 21, 24],
    [14, 17, 20, 23],
    [13, 16, 19, 22],
    [12, 15, 18, 21],
    [12, 14, 17, 20],
    [11, 14, 16, 19],
    [11, 13, 15, 18],
    [10, 12, 15, 17],
    [10, 12, 14, 16],
    [9, 11, 13, 15],
    [9, 11, 12, 14],
    [8, 10, 12, 14],
    [8, 9, 11, 13],
    [7, 9, 11, 12],
    [7, 9, 10, 12],
    [7, 8, 10, 11],
    [6, 8, 9, 11],
    [6, 7, 9, 10],
    [6, 7, 8, 9],
    [2, 2, 2, 2],
];

/// `transIdxLps` (H.265 table 9-53).
const TRANS_LPS: [u8; 64] = [
    0, 0, 1, 2, 2, 4, 4, 5, 6, 7, 8, 9, 9, 11, 11, 12, 13, 13, 15, 15, 16, 16, 18, 18, 19, 19, 21, 21, 22, 22, 23, 24,
    24, 25, 26, 26, 27, 27, 28, 29, 29, 30, 30, 30, 31, 32, 32, 33, 33, 33, 34, 34, 35, 35, 35, 36, 36, 36, 37, 37, 37,
    38, 38, 63,
];

const IDR_W_RADL: u8 = 19;
const IDR_N_LP: u8 = 20;
const SPS_NUT: u8 = 33;
const PPS_NUT: u8 = 34;
/// Enough of a slice NAL to read its header up to the long-term list.
const SLICE_HEAD: usize = 160;

/// What the host's SPS fixes, as far as a black picture needs it.
#[derive(Clone)]
struct Sps {
    id: u32,
    width: u32,
    height: u32,
    bit_depth: u32,
    lsb_bits: u32,
    /// `split_cu_flag` is coded at the 32×32 CTB (the minimum CU is smaller).
    split_cu: bool,
    /// `part_mode` is coded (the minimum CU is the CTB).
    part_mode: bool,
    /// `split_transform_flag` is coded at depth 0.
    split_tu: bool,
    /// `pcm_flag` is coded for a 32×32 CU.
    pcm: bool,
    sao: bool,
    temporal_mvp: bool,
    long_term: bool,
    lt_sps: Vec<u32>,
    /// The SPS's short-term sets, each as POCs relative to the picture: negatives nearest
    /// first, then positives nearest first — the order inter-set prediction counts in.
    sets: Vec<Vec<i32>>,
}

/// What the host's PPS fixes, as far as a black picture needs it.
#[derive(Clone)]
struct Pps {
    id: u32,
    sps_id: u32,
    output_flag: bool,
    extra_bits: u32,
    init_qp: i32,
    cabac_init_present: bool,
    weighted_pred: bool,
    cu_qp_delta: bool,
    chroma_qp_offsets: bool,
    transquant_bypass: bool,
    lf_across: bool,
    deblock_override: bool,
    deblock_disabled: bool,
    header_ext: bool,
}

/// The last picture the decoder took, as the black picture after it needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Last {
    lsb: u32,
    /// Its short-term references, POCs relative to it.
    refs: Vec<i32>,
    /// Its long-term references, by POC lsb.
    lts: Vec<u32>,
}

/// What to feed in a refresh the host left empty.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Filler {
    /// Video black.
    Black,
    /// The last host picture again, so a still scene does not sit on black: the host sends
    /// nothing while nothing changes.
    Copy,
}

/// Reads the host's parameter sets and picture headers as they pass, and writes the black
/// picture that may follow the last one.
#[derive(Default)]
pub(super) struct BlackFrames {
    sps: Option<Sps>,
    pps: Option<Pps>,
    last: Option<Last>,
    /// The fillers' slice data, which the parameter sets alone decide: written once, on first use.
    /// Writing it takes a C1 about 2 ms, too long at the moment a filler is due.
    black_data: Option<Vec<u8>>,
    copy_data: Option<Vec<u8>>,
}

impl BlackFrames {
    /// Run on every AU or piece the decoder took. Reads its parameter sets, if any, and the head
    /// of its first slice, and stops there: the slice data is most of the AU.
    pub(super) fn note_fed(&mut self, au: &[u8]) {
        let mut at = 0;
        while let Some(start) = next_nal(au, at) {
            let Some(&head) = au.get(start) else { return };
            // Up to the next start code; a trailing zero left on it reads as padding.
            let whole = || &au[start..next_nal(au, start).map_or(au.len(), |next| next - 3)];
            match (head >> 1) & 0x3f {
                SPS_NUT => {
                    self.sps = parse_sps(&unescape(whole(), usize::MAX));
                    self.forget_data();
                }
                PPS_NUT => {
                    self.pps = parse_pps(&unescape(whole(), usize::MAX));
                    self.forget_data();
                }
                0..=31 => {
                    if au.get(start + 2).is_some_and(|b| b & 0x80 != 0) {
                        self.last = self.parse_slice(&unescape(&au[start..], SLICE_HEAD));
                    }
                    return;
                }
                _ => {}
            }
            at = start;
        }
    }

    /// The filler picture to feed after the last picture taken, as one Annex-B NAL unit. `None`
    /// before the first picture, or for a stream this can't write one for.
    pub(super) fn picture(&mut self, filler: Filler) -> Option<Vec<u8>> {
        let (sps, pps, last) = (self.sps.as_ref()?, self.pps.as_ref()?, self.last.as_ref()?);
        let (head, data) = match filler {
            Filler::Black => (
                black_head(sps, pps, last)?,
                self.black_data.get_or_insert_with(|| black_data(sps, pps)),
            ),
            Filler::Copy => (
                copy_head(sps, pps, last)?,
                self.copy_data.get_or_insert_with(|| copy_data(sps, pps)),
            ),
        };
        Some(nal(head, data))
    }

    fn forget_data(&mut self) {
        self.black_data = None;
        self.copy_data = None;
    }

    fn parse_slice(&self, rbsp: &[u8]) -> Option<Last> {
        let (sps, pps) = (self.sps.as_ref()?, self.pps.as_ref()?);
        let nal_type = (rbsp.first()? >> 1) & 0x3f;
        let mut r = BitReader::new(rbsp, 16);
        r.bit()?; // first_slice_segment_in_pic_flag, checked by the caller
        if (16..=23).contains(&nal_type) {
            r.bit()?; // no_output_of_prior_pics_flag
        }
        if r.ue()? != pps.id || pps.sps_id != sps.id {
            return None;
        }
        r.skip(pps.extra_bits)?;
        r.ue()?; // slice_type
        if pps.output_flag {
            r.bit()?;
        }
        if nal_type == IDR_W_RADL || nal_type == IDR_N_LP {
            return Some(Last {
                lsb: 0,
                refs: Vec::new(),
                lts: Vec::new(),
            });
        }
        let lsb = r.bits(sps.lsb_bits)?;
        let refs = if r.bit()? == 1 {
            let idx = if sps.sets.len() > 1 {
                r.bits(ceil_log2(sps.sets.len()))?
            } else {
                0
            };
            sps.sets.get(idx as usize)?.clone()
        } else {
            short_term_set(&mut r, sps.sets.len(), &sps.sets, true)?
        };
        let mut lts = Vec::new();
        if sps.long_term {
            let from_sps = if sps.lt_sps.is_empty() { 0 } else { r.ue()? };
            let count = from_sps + r.ue()?;
            for i in 0..count {
                if i < from_sps {
                    let idx = if sps.lt_sps.len() > 1 {
                        r.bits(ceil_log2(sps.lt_sps.len()))?
                    } else {
                        0
                    };
                    lts.push(*sps.lt_sps.get(idx as usize)?);
                } else {
                    lts.push(r.bits(sps.lsb_bits)?);
                    r.bit()?; // used_by_curr_pic_lt_flag
                }
                if r.bit()? == 1 {
                    return None; // delta_poc_msb_present_flag: an lsb alone no longer names it
                }
            }
        }
        Some(Last { lsb, refs, lts })
    }
}

/// A filler slice's header up to its SAO flags: a `TRAIL_N` `ahead` POCs past `last` (see the
/// module notes), keeping every picture `last` kept and `last` itself — which a P slice
/// (`predicts`) uses as its one reference.
fn slice_head(sps: &Sps, pps: &Pps, last: &Last, ahead: i32, predicts: bool) -> Option<BitWriter> {
    if last.refs.iter().any(|&p| p > 0) {
        return None;
    }
    let mut keep: Vec<i32> = last.refs.iter().map(|&p| p - ahead).collect();
    keep.push(-ahead);
    keep.sort_unstable();
    keep.dedup();
    keep.reverse();
    let lsb = (last.lsb + ahead.unsigned_abs()) & ((1 << sps.lsb_bits) - 1);

    let mut w = BitWriter::default();
    w.bits(16, 0x0001); // nal_unit_type 0 (TRAIL_N), layer 0, temporal id 0
    w.bit(1); // first_slice_segment_in_pic_flag
    w.ue(pps.id);
    w.bits(pps.extra_bits, 0);
    w.ue(if predicts { 1 } else { 2 }); // P or I
    if pps.output_flag {
        w.bit(1);
    }
    w.bits(sps.lsb_bits, lsb);
    w.bit(0); // short_term_ref_pic_set_sps_flag
    if !sps.sets.is_empty() {
        w.bit(0); // inter_ref_pic_set_prediction_flag
    }
    w.ue(u32::try_from(keep.len()).ok()?);
    w.ue(0);
    let mut prev = 0;
    for &p in &keep {
        w.ue(u32::try_from(prev - p - 1).ok()?);
        w.bit(u32::from(predicts && p == -ahead)); // used_by_curr_pic_s0_flag
        prev = p;
    }
    if sps.long_term {
        if !sps.lt_sps.is_empty() {
            w.ue(0);
        }
        w.ue(u32::try_from(last.lts.len()).ok()?);
        for &lt in &last.lts {
            w.bits(sps.lsb_bits, lt);
            w.bit(0); // used_by_curr_pic_lt_flag
            w.bit(0); // delta_poc_msb_present_flag
        }
    }
    if sps.temporal_mvp {
        w.bit(0);
    }
    if sps.sao {
        w.bit(0);
        w.bit(0);
    }
    Some(w)
}

/// A filler slice's header from its QP on, through `byte_alignment()`.
fn slice_tail(w: &mut BitWriter, pps: &Pps, qp: i32) {
    w.se(qp - pps.init_qp);
    if pps.chroma_qp_offsets {
        w.se(0);
        w.se(0);
    }
    if pps.deblock_override {
        w.bit(0);
    }
    if pps.lf_across && !pps.deblock_disabled {
        w.bit(1);
    }
    if pps.header_ext {
        w.ue(0);
    }
    w.bit(1); // byte_alignment()
    w.align();
}

/// The black picture's QP. Qp'Y = 28 whatever the depth: the DC level L then reconstructs to
/// exactly L / 2.
fn black_qp(sps: &Sps) -> i32 {
    28 - 6 * (sps.bit_depth as i32 - 8)
}

/// The slice header of the black picture after `last`.
fn black_head(sps: &Sps, pps: &Pps, last: &Last) -> Option<BitWriter> {
    // Just under half the lsb range ahead: see the module notes.
    let ahead = (1i32 << (sps.lsb_bits - 1)) - 1;
    let mut w = slice_head(sps, pps, last, ahead, false)?;
    slice_tail(&mut w, pps, black_qp(sps));
    Some(w)
}

/// Its slice data, which starts on a byte and owes nothing to the header but the QP.
fn black_data(sps: &Sps, pps: &Pps) -> Vec<u8> {
    let qp = black_qp(sps);
    let mid = 1i32 << (sps.bit_depth - 1);
    let black = 16i32 << (sps.bit_depth - 8);
    let level = 2 * (mid - black); // magnitude; the sign is negative

    let mut c = Cabac::new(BitWriter::default());
    let mut split_cu = Ctx::new(139, qp);
    let mut bypass = Ctx::new(154, qp);
    let mut part_mode = Ctx::new(184, qp);
    let mut prev_intra = Ctx::new(184, qp);
    let mut chroma = Ctx::new(63, qp);
    let mut split_tu = Ctx::new(153, qp);
    let mut cbf_chroma = Ctx::new(94, qp);
    let mut cbf_luma = Ctx::new(141, qp);
    let mut qp_delta = Ctx::new(154, qp);
    let mut last_x = Ctx::new(111, qp);
    let mut last_y = Ctx::new(111, qp);
    let mut greater1 = Ctx::new(92, qp);
    let mut greater2 = Ctx::new(138, qp);
    let ctus = (sps.width / 32) * (sps.height / 32);
    for ctu in 0..ctus {
        let residual = ctu == 0;
        if sps.split_cu {
            c.decision(&mut split_cu, 0);
        }
        if pps.transquant_bypass {
            c.decision(&mut bypass, 0);
        }
        if sps.part_mode {
            c.decision(&mut part_mode, 1); // 2Nx2N
        }
        if sps.pcm {
            c.terminate(0);
        }
        c.decision(&mut prev_intra, 1);
        c.bypass(0); // mpm_idx 0: planar, first in every candidate list here
        c.decision(&mut chroma, 0); // mode 4: as luma
        if sps.split_tu {
            c.decision(&mut split_tu, 0);
        }
        c.decision(&mut cbf_chroma, 0);
        c.decision(&mut cbf_chroma, 0);
        c.decision(&mut cbf_luma, u8::from(residual));
        if residual {
            if pps.cu_qp_delta {
                c.decision(&mut qp_delta, 0);
            }
            c.decision(&mut last_x, 0);
            c.decision(&mut last_y, 0);
            c.decision(&mut greater1, 1);
            c.decision(&mut greater2, 1);
            c.bypass(1); // negative
            let rest = level.unsigned_abs() - 3; // coeff_abs_level_remaining, Rice parameter 0
            if rest < 3 {
                for _ in 0..rest {
                    c.bypass(1);
                }
                c.bypass(0);
            } else {
                let mut extra = 0;
                while (1 << (extra + 1)) + 2 <= rest {
                    extra += 1;
                }
                for _ in 0..extra + 3 {
                    c.bypass(1);
                }
                c.bypass(0);
                let suffix = rest - ((1 << extra) + 2);
                for k in (0..extra).rev() {
                    c.bypass(u8::from((suffix >> k) & 1 == 1));
                }
            }
        }
        c.terminate(u8::from(ctu + 1 == ctus));
    }
    c.finish().into_bytes()
}

/// The slice header of the picture after `last` that copies it: a P slice of skipped CUs on `last`.
/// Every CU merges the one candidate there is — a zero vector on reference 0, from no neighbour or
/// from a skipped one — so with no residual and nothing for the deblocker, it decodes to `last` bit
/// for bit.
fn copy_head(sps: &Sps, pps: &Pps, last: &Last) -> Option<BitWriter> {
    if pps.weighted_pred {
        return None;
    }
    // One under the black picture's, so the two never share a POC.
    let ahead = (1i32 << (sps.lsb_bits - 1)) - 2;
    let mut w = slice_head(sps, pps, last, ahead, true)?;
    w.bit(1); // num_ref_idx_active_override_flag
    w.ue(0); // one reference
    if pps.cabac_init_present {
        w.bit(0);
    }
    w.ue(4); // five_minus_max_num_merge_cand: one candidate, so no merge_idx
    slice_tail(&mut w, pps, pps.init_qp);
    Some(w)
}

/// Its slice data.
fn copy_data(sps: &Sps, pps: &Pps) -> Vec<u8> {
    let qp = pps.init_qp;
    let mut c = Cabac::new(BitWriter::default());
    let mut split_cu = Ctx::new(107, qp);
    let mut bypass = Ctx::new(154, qp);
    let mut skip = [Ctx::new(197, qp), Ctx::new(185, qp), Ctx::new(201, qp)];
    let columns = sps.width / 32;
    let ctus = columns * (sps.height / 32);
    for ctu in 0..ctus {
        if sps.split_cu {
            c.decision(&mut split_cu, 0);
        }
        if pps.transquant_bypass {
            c.decision(&mut bypass, 0);
        }
        // Context: how many of the left and upper neighbours exist (all are skipped).
        let neighbours = usize::from(ctu % columns > 0) + usize::from(ctu >= columns);
        c.decision(&mut skip[neighbours], 1);
        c.terminate(u8::from(ctu + 1 == ctus));
    }
    c.finish().into_bytes()
}

/// A slice's header and data as one Annex-B NAL unit.
fn nal(head: BitWriter, data: &[u8]) -> Vec<u8> {
    let mut rbsp = head.into_bytes();
    rbsp.extend_from_slice(data);
    let mut out = vec![0, 0, 0, 1];
    escape_into(&rbsp, &mut out);
    out
}

fn parse_sps(rbsp: &[u8]) -> Option<Sps> {
    let mut r = BitReader::new(rbsp, 16);
    r.skip(4)?; // sps_video_parameter_set_id
    let sub_layers = r.bits(3)? + 1;
    r.bit()?;
    profile_tier_level(&mut r, sub_layers)?;
    let id = r.ue()?;
    if r.ue()? != 1 {
        return None; // 4:2:0 only
    }
    let width = r.ue()?;
    let height = r.ue()?;
    if r.bit()? == 1 {
        for _ in 0..4 {
            r.ue()?;
        }
    }
    let bit_depth = r.ue()? + 8;
    if r.ue()? + 8 != bit_depth || bit_depth > 12 {
        return None;
    }
    let lsb_bits = r.ue()? + 4;
    let first_layer = if r.bit()? == 1 { 0 } else { sub_layers - 1 };
    for _ in first_layer..sub_layers {
        r.ue()?;
        r.ue()?;
        r.ue()?;
    }
    let min_cb = r.ue()? + 3;
    let ctb = min_cb + r.ue()?;
    let min_tb = r.ue()? + 2;
    let max_tb = min_tb + r.ue()?;
    r.ue()?; // max_transform_hierarchy_depth_inter
    let depth_intra = r.ue()?;
    if ctb != 5 || max_tb != 5 || width % 32 != 0 || height % 32 != 0 {
        return None;
    }
    if r.bit()? == 1 {
        return None; // scaling lists: the DC level would no longer be exact
    }
    r.bit()?; // amp
    let sao = r.bit()? == 1;
    let mut pcm = false;
    if r.bit()? == 1 {
        r.skip(8)?;
        let min_pcm = r.ue()? + 3;
        let max_pcm = min_pcm + r.ue()?;
        r.bit()?;
        pcm = (min_pcm..=max_pcm).contains(&5);
    }
    let count = r.ue()? as usize;
    let mut sets: Vec<Vec<i32>> = Vec::with_capacity(count);
    for idx in 0..count {
        let set = short_term_set(&mut r, idx, &sets, false)?;
        sets.push(set);
    }
    let long_term = r.bit()? == 1;
    let mut lt_sps = Vec::new();
    if long_term {
        for _ in 0..r.ue()? {
            lt_sps.push(r.bits(lsb_bits)?);
            r.bit()?;
        }
    }
    let temporal_mvp = r.bit()? == 1;
    Some(Sps {
        id,
        width,
        height,
        bit_depth,
        lsb_bits,
        split_cu: min_cb < 5,
        part_mode: min_cb == 5,
        split_tu: depth_intra > 0,
        pcm,
        sao,
        temporal_mvp,
        long_term,
        lt_sps,
        sets,
    })
}

fn profile_tier_level(r: &mut BitReader<'_>, sub_layers: u32) -> Option<()> {
    r.skip(2 + 1)?;
    // Main and Main 10 only: range extensions change the residual coding written here.
    if !matches!(r.bits(5)?, 1 | 2) {
        return None;
    }
    r.skip(32 + 48 + 8)?;
    let mut present = Vec::new();
    for _ in 1..sub_layers {
        present.push((r.bit()? == 1, r.bit()? == 1));
    }
    if sub_layers > 1 {
        r.skip(2 * (9 - sub_layers))?;
    }
    for (profile, level) in present {
        if profile {
            r.skip(88)?;
        }
        if level {
            r.skip(8)?;
        }
    }
    Some(())
}

fn parse_pps(rbsp: &[u8]) -> Option<Pps> {
    let mut r = BitReader::new(rbsp, 16);
    let id = r.ue()?;
    let sps_id = r.ue()?;
    r.bit()?; // dependent_slice_segments_enabled_flag
    let output_flag = r.bit()? == 1;
    let extra_bits = r.bits(3)?;
    r.bit()?; // sign_data_hiding_enabled_flag: no effect on a lone coefficient
    let cabac_init_present = r.bit()? == 1;
    r.ue()?;
    r.ue()?;
    let init_qp = 26 + r.se()?;
    r.bit()?; // constrained_intra_pred_flag
    r.bit()?; // transform_skip_enabled_flag: 4×4 blocks only
    let cu_qp_delta = r.bit()? == 1;
    if cu_qp_delta {
        r.ue()?;
    }
    r.se()?;
    r.se()?;
    let chroma_qp_offsets = r.bit()? == 1;
    let weighted_pred = r.bit()? == 1;
    r.bit()?; // weighted_bipred_flag
    let transquant_bypass = r.bit()? == 1;
    if r.bit()? == 1 || r.bit()? == 1 {
        return None; // tiles or WPP: entry points and another CTB order
    }
    let lf_across = r.bit()? == 1;
    let (mut deblock_override, mut deblock_disabled) = (false, false);
    if r.bit()? == 1 {
        deblock_override = r.bit()? == 1;
        deblock_disabled = r.bit()? == 1;
        if !deblock_disabled {
            r.se()?;
            r.se()?;
        }
    }
    if r.bit()? == 1 {
        return None; // pps_scaling_list_data_present_flag
    }
    r.bit()?; // lists_modification_present_flag
    r.ue()?; // log2_parallel_merge_level_minus2
    let header_ext = r.bit()? == 1;
    Some(Pps {
        id,
        sps_id,
        output_flag,
        extra_bits,
        init_qp,
        cabac_init_present,
        weighted_pred,
        cu_qp_delta,
        chroma_qp_offsets,
        transquant_bypass,
        lf_across,
        deblock_override,
        deblock_disabled,
        header_ext,
    })
}

/// `st_ref_pic_set(idx)`: the set's POCs relative to the picture, negatives nearest first then
/// positives nearest first. `earlier` are the SPS's sets before it, for inter-set prediction;
/// `in_slice` for the set a slice header carries, which may predict from any of them.
fn short_term_set(r: &mut BitReader<'_>, idx: usize, earlier: &[Vec<i32>], in_slice: bool) -> Option<Vec<i32>> {
    if idx != 0 && r.bit()? == 1 {
        let delta_idx = if in_slice { r.ue()? as usize + 1 } else { 1 };
        let base = earlier.get(idx.checked_sub(delta_idx)?)?;
        let sign = r.bit()?;
        let magnitude = i32::try_from(r.ue()? + 1).ok()?;
        let delta = if sign == 1 { -magnitude } else { magnitude };
        let mut set = Vec::new();
        for j in 0..=base.len() {
            let used = r.bit()? == 1;
            let kept = used || r.bit()? == 1;
            let poc = base.get(j).copied().unwrap_or(0) + delta;
            if kept && poc != 0 {
                set.push(poc);
            }
        }
        let mut negative: Vec<i32> = set.iter().copied().filter(|&p| p < 0).collect();
        let mut positive: Vec<i32> = set.into_iter().filter(|&p| p > 0).collect();
        negative.sort_unstable();
        negative.reverse();
        positive.sort_unstable();
        negative.extend(positive);
        return Some(negative);
    }
    let negatives = r.ue()?;
    let positives = r.ue()?;
    let mut set = Vec::new();
    let mut poc = 0i32;
    for _ in 0..negatives {
        poc -= i32::try_from(r.ue()? + 1).ok()?;
        r.bit()?;
        set.push(poc);
    }
    poc = 0;
    for _ in 0..positives {
        poc += i32::try_from(r.ue()? + 1).ok()?;
        r.bit()?;
        set.push(poc);
    }
    Some(set)
}

fn ceil_log2(n: usize) -> u32 {
    usize::BITS - (n - 1).leading_zeros()
}

/// Where the first NAL unit starting at or after `from` begins, past its start code.
fn next_nal(au: &[u8], from: usize) -> Option<usize> {
    au.get(from..)?
        .windows(3)
        .position(|w| w == [0, 0, 1])
        .map(|at| from + at + 3)
}

/// The first `limit` bytes of a NAL unit with its emulation-prevention bytes removed.
fn unescape(nal: &[u8], limit: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len().min(limit));
    let mut zeros = 0;
    for &b in nal.iter().take(limit) {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    out
}

fn escape_into(rbsp: &[u8], out: &mut Vec<u8>) {
    let mut zeros = 0;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
}

struct BitReader<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8], at: usize) -> Self {
        Self { data, at }
    }

    fn bit(&mut self) -> Option<u32> {
        let byte = self.data.get(self.at / 8)?;
        let bit = (byte >> (7 - self.at % 8)) & 1;
        self.at += 1;
        Some(u32::from(bit))
    }

    fn bits(&mut self, n: u32) -> Option<u32> {
        let mut v = 0;
        for _ in 0..n {
            v = (v << 1) | self.bit()?;
        }
        Some(v)
    }

    fn skip(&mut self, n: u32) -> Option<()> {
        for _ in 0..n {
            self.bit()?;
        }
        Some(())
    }

    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        let rest = self.bits(zeros)?;
        u32::try_from((1u64 << zeros) - 1 + u64::from(rest)).ok()
    }

    fn se(&mut self) -> Option<i32> {
        let k = i64::from(self.ue()?);
        let v = if k % 2 == 1 { (k + 1) / 2 } else { -(k / 2) };
        i32::try_from(v).ok()
    }
}

#[derive(Default)]
struct BitWriter {
    bytes: Vec<u8>,
    current: u8,
    filled: u32,
}

impl BitWriter {
    fn bit(&mut self, bit: u32) {
        self.current = (self.current << 1) | u8::from(bit & 1 == 1);
        self.filled += 1;
        if self.filled == 8 {
            self.bytes.push(self.current);
            self.current = 0;
            self.filled = 0;
        }
    }

    fn bits(&mut self, n: u32, v: u32) {
        for i in (0..n).rev() {
            self.bit((v >> i) & 1);
        }
    }

    fn ue(&mut self, v: u32) {
        let coded = u64::from(v) + 1;
        let len = u64::BITS - coded.leading_zeros();
        for _ in 1..len {
            self.bit(0);
        }
        for i in (0..len).rev() {
            self.bit(u32::from((coded >> i) & 1 == 1));
        }
    }

    fn se(&mut self, v: i32) {
        let magnitude = v.unsigned_abs() * 2;
        self.ue(if v > 0 { magnitude - 1 } else { magnitude });
    }

    fn align(&mut self) {
        while self.filled != 0 {
            self.bit(0);
        }
    }

    fn into_bytes(mut self) -> Vec<u8> {
        self.align();
        self.bytes
    }
}

/// One CABAC context: `pStateIdx` and `valMps`.
struct Ctx {
    state: u8,
    mps: u8,
}

impl Ctx {
    /// H.265 9.3.2.2 from the context's `initValue` and the slice QP.
    fn new(init: u8, qp: i32) -> Self {
        let slope = i32::from(init >> 4) * 5 - 45;
        let offset = (i32::from(init & 15) << 3) - 16;
        let pre = (((slope * qp.clamp(0, 51)) >> 4) + offset).clamp(1, 126);
        if pre <= 63 {
            Self {
                state: u8::try_from(63 - pre).unwrap_or(0),
                mps: 0,
            }
        } else {
            Self {
                state: u8::try_from(pre - 64).unwrap_or(0),
                mps: 1,
            }
        }
    }
}

/// The standard's arithmetic encoder (H.265 9.3.4.3), appending to a [`BitWriter`].
struct Cabac {
    w: BitWriter,
    low: u32,
    range: u32,
    first: bool,
    outstanding: u32,
}

impl Cabac {
    fn new(w: BitWriter) -> Self {
        Self {
            w,
            low: 0,
            range: 510,
            first: true,
            outstanding: 0,
        }
    }

    fn put(&mut self, bit: u32) {
        if self.first {
            self.first = false;
        } else {
            self.w.bit(bit);
        }
        while self.outstanding > 0 {
            self.w.bit(1 - bit);
            self.outstanding -= 1;
        }
    }

    fn renorm(&mut self) {
        while self.range < 256 {
            if self.low < 256 {
                self.put(0);
            } else if self.low >= 512 {
                self.low -= 512;
                self.put(1);
            } else {
                self.low -= 256;
                self.outstanding += 1;
            }
            self.range <<= 1;
            self.low <<= 1;
        }
    }

    fn decision(&mut self, ctx: &mut Ctx, bin: u8) {
        let lps = u32::from(RANGE_LPS[usize::from(ctx.state)][((self.range >> 6) & 3) as usize]);
        self.range -= lps;
        if bin == ctx.mps {
            ctx.state = (ctx.state + 1).min(62);
        } else {
            self.low += self.range;
            self.range = lps;
            if ctx.state == 0 {
                ctx.mps = 1 - ctx.mps;
            }
            ctx.state = TRANS_LPS[usize::from(ctx.state)];
        }
        self.renorm();
    }

    fn bypass(&mut self, bin: u8) {
        self.low <<= 1;
        if bin == 1 {
            self.low += self.range;
        }
        if self.low >= 1024 {
            self.put(1);
            self.low -= 1024;
        } else if self.low < 512 {
            self.put(0);
        } else {
            self.low -= 512;
            self.outstanding += 1;
        }
    }

    /// A terminating bin; `1` also flushes, its last bit being `rbsp_stop_one_bit`.
    fn terminate(&mut self, bin: u8) {
        self.range -= 2;
        if bin == 1 {
            self.low += self.range;
            self.range = 2;
            self.renorm();
            self.put((self.low >> 9) & 1);
            self.w.bits(2, ((self.low >> 7) & 3) | 1);
        } else {
            self.renorm();
        }
    }

    fn finish(self) -> BitWriter {
        self.w
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The host's parameter sets and the heads of three of its pictures (NVENC HEVC Main 10,
    // 3840×2176, an 8-bit POC lsb, three long-term references). The expected black pictures come
    // from the reference model this was ported from (`TestLatence/noire_hevc.py`), whose output
    // FFmpeg decodes to video black while every host picture around it decodes bit-exact.
    const SPS: [u8; 50] = [
        0x42, 0x01, 0x01, 0x22, 0x20, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x9c,
        0xa0, 0x01, 0xe0, 0x20, 0x02, 0x20, 0x7c, 0x4b, 0x65, 0x9b, 0x4a, 0x42, 0x11, 0x93, 0xf6, 0x60, 0x2d, 0x42,
        0x44, 0x02, 0x41, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00, 0x78, 0x08,
    ];
    const PPS: [u8; 7] = [0x44, 0x01, 0xc0, 0xf3, 0xc0, 0xcd, 0x90];
    /// POC lsb 1, the SPS's short-term set, long-term 245/249/253.
    const SLICE_SPS_SET: [u8; 40] = [
        0x02, 0x01, 0xd0, 0x0c, 0x9e, 0xb7, 0xcd, 0xfb, 0x62, 0x3f, 0x52, 0x6c, 0x08, 0x0f, 0xce, 0x80, 0x21, 0xd9,
        0x3d, 0x02, 0x95, 0xbe, 0xd9, 0x87, 0x0e, 0xda, 0x01, 0x11, 0xa6, 0xec, 0xd2, 0x22, 0x3b, 0x11, 0xc8, 0xae,
        0xc1, 0x7a, 0xd2, 0xee,
    ];
    /// POC lsb 2, an explicit short-term set, long-term 1/249/253.
    const SLICE_OWN_SET: [u8; 40] = [
        0x02, 0x01, 0xd0, 0x10, 0xeb, 0x10, 0x06, 0xf9, 0xbf, 0x6d, 0x51, 0xf8, 0xe2, 0x0b, 0x71, 0x81, 0x0a, 0x02,
        0x0c, 0x5c, 0x89, 0xc3, 0xa7, 0xc0, 0x95, 0x8a, 0x2f, 0x82, 0xb6, 0x8a, 0xa4, 0x67, 0xea, 0x63, 0xc8, 0x0b,
        0xc8, 0x53, 0xf5, 0x73,
    ];
    const SLICE_IDR: [u8; 8] = [0x26, 0x01, 0xaf, 0x06, 0xb8, 0x95, 0xe1, 0x62];

    fn annexb(nals: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for nal in nals {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nal);
        }
        out
    }

    fn fnv1a(bytes: &[u8]) -> u64 {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for &b in bytes {
            hash = (hash ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        }
        hash
    }

    fn black_after(slice: &[u8]) -> Vec<u8> {
        let mut frames = BlackFrames::default();
        frames.note_fed(&annexb(&[&SPS, &PPS, slice]));
        let picture = frames.picture(Filler::Black).expect("a black picture");
        assert_eq!(&picture[..4], &[0, 0, 0, 1]);
        picture[4..].to_vec()
    }

    #[test]
    fn reads_the_host_headers() {
        let mut frames = BlackFrames::default();
        frames.note_fed(&annexb(&[&SPS, &PPS, &SLICE_SPS_SET]));
        let sps = frames.sps.as_ref().expect("SPS");
        assert_eq!((sps.width, sps.height), (3840, 2176));
        assert_eq!((sps.bit_depth, sps.lsb_bits), (10, 8));
        assert_eq!(sps.sets, vec![vec![-1, -2]]);
        assert!(sps.long_term && sps.sao && sps.split_cu && sps.split_tu && !sps.pcm);
        assert_eq!(
            frames.last,
            Some(Last {
                lsb: 1,
                refs: vec![-1, -2],
                lts: vec![245, 249, 253],
            })
        );
        frames.note_fed(&annexb(&[&SLICE_OWN_SET]));
        assert_eq!(
            frames.last,
            Some(Last {
                lsb: 2,
                refs: vec![-2, -3],
                lts: vec![1, 249, 253],
            })
        );
    }

    #[test]
    fn matches_the_reference_model() {
        let black = black_after(&SLICE_SPS_SET);
        assert_eq!((black.len(), fnv1a(&black)), (1888, 0xea66_3c6b_b3d7_e561));
        let black = black_after(&SLICE_OWN_SET);
        assert_eq!((black.len(), fnv1a(&black)), (1889, 0x8259_dd51_7e6c_2cb8));
        let black = black_after(&SLICE_IDR);
        assert_eq!((black.len(), fnv1a(&black)), (1883, 0x3aad_afe8_0d78_5585));
    }

    #[test]
    fn copies_match_the_reference_model() {
        for (slice, len, hash) in [
            (&SLICE_SPS_SET, 117, 0x54af_7916_a480_4c6f),
            (&SLICE_OWN_SET, 118, 0x570b_4f64_8191_53b4),
        ] {
            let mut frames = BlackFrames::default();
            frames.note_fed(&annexb(&[&SPS, &PPS, slice]));
            let copy = frames.picture(Filler::Copy).expect("a copy");
            assert_eq!((copy.len() - 4, fnv1a(&copy[4..])), (len, hash));
        }
    }

    /// The slice data kept from one filler serves the next, whatever the picture between them.
    #[test]
    fn kept_data_matches_the_reference_model() {
        let mut frames = BlackFrames::default();
        frames.note_fed(&annexb(&[&SPS, &PPS, &SLICE_SPS_SET]));
        assert!(frames.picture(Filler::Black).is_some() && frames.picture(Filler::Copy).is_some());
        frames.note_fed(&annexb(&[&SLICE_OWN_SET]));
        let black = frames.picture(Filler::Black).expect("a black picture");
        assert_eq!(fnv1a(&black[4..]), 0x8259_dd51_7e6c_2cb8);
        let copy = frames.picture(Filler::Copy).expect("a copy");
        assert_eq!(fnv1a(&copy[4..]), 0x570b_4f64_8191_53b4);
        frames.note_fed(&annexb(&[&PPS]));
        assert!(frames.black_data.is_none() && frames.copy_data.is_none());
    }

    #[test]
    fn nothing_before_a_picture() {
        let mut frames = BlackFrames::default();
        frames.note_fed(&annexb(&[&SPS, &PPS]));
        assert!(frames.picture(Filler::Black).is_none());
        assert!(frames.picture(Filler::Copy).is_none());
    }
}
