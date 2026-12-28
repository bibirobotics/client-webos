//! Which cipher this client asks the host for. The app and `pfprobe` both build this file, so it
//! uses nothing else of the crate.

use punktfunk_core::quic;

/// Bench switch: while this file exists, a connection asks for `ChaCha20`, to compare the two.
const NO_AES_FILE: &str = "/media/developer/apps/usr/palm/applications/io.unom.punktfunk.client-webos/no_aes";

/// `VIDEO_CAP_CHACHA20` only on CPUs without the `ARMv8` AES and PMULL instructions, which AES-GCM
/// needs both of; with them the host's default AES-GCM is faster. A ≥0.17.2 host picks `ChaCha20`
/// up; older hosts ignore the bit.
pub(crate) fn cipher_caps() -> u8 {
    #[cfg(target_arch = "arm")]
    const HWCAP2_AES_PMULL: libc::c_ulong = 0b11;
    #[cfg(target_arch = "arm")]
    // SAFETY: `getauxval` only reads the process's auxiliary vector.
    let has_aes = unsafe { libc::getauxval(libc::AT_HWCAP2) } & HWCAP2_AES_PMULL == HWCAP2_AES_PMULL;
    #[cfg(not(target_arch = "arm"))]
    let has_aes = true;
    let aes = has_aes && !std::path::Path::new(NO_AES_FILE).exists();
    tracing::info!("cipher: AES-GCM asked for: {aes} (CPU has it: {has_aes})");
    if aes {
        0
    } else {
        quic::VIDEO_CAP_CHACHA20
    }
}
