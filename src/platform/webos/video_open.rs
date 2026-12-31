//! Whether the TV opened its video output before its decoder, read from the kernel log.
//!
//! A race inside the TV, seen on a C1: the output normally opens some 65 ms after the decoder, on
//! the stream's own format. Now and then it opens first, on a 1920x1080 60 Hz placeholder, and a
//! 120 Hz stream then holds pictures for three and four refreshes until it is loaded again. NDL
//! reports nothing, and what the app does is the same either way.

/// The most the output and the decoder of one load open apart. An older load's are further away.
const SAME_LOAD_SECS: f64 = 0.5;
/// The same where the output came first: the decoder waits for the first picture, which took a host
/// 1.8 s once.
const EARLY_LOAD_SECS: f64 = 3.0;

/// `syslog(2)`: read what the log holds, and leave it there.
const SYSLOG_ACTION_READ_ALL: libc::c_int = 3;
/// The kernel's own buffer is as large on a C1.
const LOG_BYTES: usize = 256 * 1024;

/// How the last load opened, or `None` where the log does not tell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Opening {
    InOrder,
    /// Output first, without its high-frame-rate mode.
    Early,
}

/// Takes a few milliseconds: not for a thread with pictures to feed.
pub fn last_opening() -> Option<Opening> {
    let log = kernel_log()?;
    opening_in(&String::from_utf8_lossy(&log))
}

fn kernel_log() -> Option<Vec<u8>> {
    let mut buf = vec![0u8; LOG_BYTES];
    // SAFETY: the kernel writes at most `buf.len()` bytes into `buf`, which outlives the call.
    let read = unsafe {
        libc::syscall(
            libc::SYS_syslog,
            SYSLOG_ACTION_READ_ALL,
            buf.as_mut_ptr(),
            buf.len() as libc::c_int,
        )
    };
    let read = usize::try_from(read).ok()?;
    buf.truncate(read);
    Some(buf)
}

/// Reads the last output opening against the last decoder opening.
fn opening_in(log: &str) -> Option<Opening> {
    let (mut output, mut decoder) = (None, None);
    for line in log.lines() {
        if line.contains("VDISP_Open") && line.contains("Open Success") {
            output = seconds(line).map(|at| (at, line.contains(" HFR(off)")));
        } else if line.contains(" init_input ") && line.contains("hfr mode") {
            decoder = seconds(line);
        }
    }
    let ((output, hfr_off), decoder) = (output?, decoder?);
    if output - decoder > SAME_LOAD_SECS || decoder - output > EARLY_LOAD_SECS {
        return None;
    }
    Some(if hfr_off && output < decoder {
        Opening::Early
    } else {
        Opening::InOrder
    })
}

/// The kernel's stamp on a line: `<4>[ 8570.232042] …`.
fn seconds(line: &str) -> Option<f64> {
    let (_, rest) = line.split_once('[')?;
    rest.split_once(']')?.0.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::{opening_in, Opening};

    fn output(at: &str, hfr: &str) -> String {
        format!(
            "<4>[ {at}] dev:vdec, message : [ 8558.400007]  vdec_vdisp NOTI                    VDISP_Open 1688:\
             VDISP0 Open Success, Mode: Dolby(off) HFR({hfr}) 8K(off) HFR internal(off) Low delay (on), Model: ADV\n"
        )
    }

    fn decoder(at: &str) -> String {
        format!(
            "<4>[ {at}] dev:vdec, message : [ 8558.423140]        vdec NOTI                    init_input 3105:\
             vdec:50d53c00, hfr mode (3840x2160) (120/1) \n"
        )
    }

    #[test]
    fn output_before_the_decoder_is_early() {
        let log = output("8570.232042", "off") + &decoder("8570.250615");
        assert_eq!(opening_in(&log), Some(Opening::Early));
    }

    #[test]
    fn output_long_before_the_first_picture_is_early() {
        let log = output("8237.887408", "off") + &decoder("8239.660570");
        assert_eq!(opening_in(&log), Some(Opening::Early));
    }

    #[test]
    fn output_after_the_decoder_is_in_order() {
        let log = decoder("8446.108439") + &output("8446.174679", "on");
        assert_eq!(opening_in(&log), Some(Opening::InOrder));
    }

    #[test]
    fn only_the_last_load_counts() {
        let early = output("8570.232042", "off") + &decoder("8570.250615");
        let good = decoder("8580.108439") + &output("8580.174679", "on");
        assert_eq!(opening_in(&(early.clone() + &good)), Some(Opening::InOrder));
        assert_eq!(
            opening_in(&(good + &early.replace("8570", "8590"))),
            Some(Opening::Early)
        );
    }

    #[test]
    fn an_older_load_or_a_missing_line_tells_nothing() {
        assert_eq!(opening_in(&(output("8560.2", "off") + &decoder("8570.2"))), None);
        assert_eq!(opening_in(&decoder("8570.2")), None);
        assert_eq!(opening_in("<6>[12.5] wlan: up\n"), None);
    }
}
