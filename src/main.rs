//! Native webOS TV client for punktfunk (see `docs/NOTES.md` for architecture).
//! Platform-gated to `target_os` = "linux" (both webOS and Linux dev boxes).
//
// `console`/`platform`/`session`/`runtime` are cfg-gated out on non-Linux hosts, so the `core`/
// `services` items (and the glob re-exports feeding them) that they consume look "never used" on
// the macOS host build. Silence that there only — the Linux CI build still surfaces real dead code.
#![cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]
// The shared gamepad shell (`pf-console-ui`), the app's only UI.
#[cfg(target_os = "linux")]
mod console;
mod core;
mod logger;
#[cfg(target_os = "linux")]
mod platform;
mod services;
#[cfg(target_os = "linux")]
mod session;

use crate::core::model::BITRATE_MAX_KBPS;

#[cfg(target_os = "linux")]
mod runtime;

#[cfg(not(target_os = "linux"))]
mod runtime {
    pub fn run() -> anyhow::Result<()> {
        anyhow::bail!(
            "punktfunk-webos only runs under target_os = \"linux\" (a native Linux box, \
             or the armv7-unknown-linux-gnueabi webOS cross target) — see Cargo.toml"
        );
    }
}

/// [`BITRATE_MAX_KBPS`] in the Mbps unit `PUNKTFUNK_ABR_MAX_MBPS` is spelled in.
const ABR_MAX_MBPS: u32 = BITRATE_MAX_KBPS / 1_000;
/// Same proven-safe target as the client's connection test. Core keeps 70% of delivered probe
/// throughput, so probing at the 200 Mbps policy ceiling can never prove that ceiling.
const ABR_PROBE_KBPS: u32 = 320_000;

/// Publishes the two automatic-bitrate knobs `punktfunk_core` reads from the environment.
///
/// `PUNKTFUNK_ABR_MAX_MBPS` clamps core's climb ceiling however it is learned;
/// `PUNKTFUNK_ABR_PROBE_KBPS` uses the connection test's proven-safe 320 Mbps target. This clears
/// core's 70% safety margin while avoiding its mode-derived 1.8 Gbps 4K120 burst. See
/// `docs/NOTES.md` § "ABR startup probe".
fn set_abr_env() {
    std::env::set_var("PUNKTFUNK_ABR_PROBE_KBPS", ABR_PROBE_KBPS.to_string());
    std::env::set_var("PUNKTFUNK_ABR_MAX_MBPS", ABR_MAX_MBPS.to_string());
}

/// Bench: with this file in the app directory the stream takes the TV's own route, Wi-Fi when both
/// are up, instead of the cable (`patches/punktfunk-wired-link.patch`). Read at launch.
const NO_CABLE_FILE: &str = "/media/developer/apps/usr/palm/applications/io.unom.punktfunk.client-webos/no_cable";

/// Tells core whether to leave the cable alone, before any connection.
fn set_wired_env() {
    if std::path::Path::new(NO_CABLE_FILE).exists() {
        std::env::set_var("PUNKTFUNK_WIRED", "0");
    }
}

fn main() -> anyhow::Result<()> {
    // Load-bearing, not belt-and-braces: `ureq` is built without a backend feature
    // (`rustls-no-provider` — see Cargo.toml for why), and its own provider resolution ends in a
    // `panic!` when no process default has been installed. The two agents built by
    // `Agent::new_with_defaults()` — external cover art and the log upload — go through exactly
    // that path, so without this call the first HTTPS request on either aborts the app. The
    // mTLS library agent is unaffected either way; it names its provider via
    // `builder_with_provider`. Must land before any thread that might issue a request.
    punktfunk_core::tls::install_default_provider();
    // Set before anything spawns a thread: `set_var` is not thread-safe, and core reads these
    // while building its data-plane pump and bitrate controller during `connect`. An older core
    // simply ignores them.
    set_abr_env();
    set_wired_env();
    runtime::run()
}

/// Repairs one made-up lost packet, on its own thread. The repair library builds its tables (8 MiB)
/// at the first loss it repairs, which would be on the receive thread: about 0.1 s without a
/// picture in the middle of a stream.
fn warm_fec() {
    let spawned = std::thread::Builder::new().name("fec-warm".into()).spawn(|| {
        let started = std::time::Instant::now();
        match repair_one() {
            Ok(_) => tracing::info!("loss repair ready in {}ms", started.elapsed().as_millis()),
            Err(e) => tracing::warn!("loss repair warm-up failed: {e}"),
        }
    });
    if let Err(e) = spawned {
        tracing::warn!("loss repair warm-up not started: {e}");
    }
}

/// Two shards of data and one of parity, the first lost and rebuilt.
fn repair_one() -> Result<Vec<Vec<u8>>, punktfunk_core::fec::FecError> {
    let coder = punktfunk_core::fec::coder_for(punktfunk_core::FecScheme::Gf16);
    let data = [vec![1u8; 64], vec![2u8; 64]];
    let parity = coder.encode(&[&data[0], &data[1]], 1)?;
    let mut received = [None, Some(data[1].clone()), parity.into_iter().next()];
    coder.reconstruct(2, 1, &mut received)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_warm_up_repairs_a_lost_shard() {
        assert_eq!(super::repair_one().unwrap(), vec![vec![1u8; 64], vec![2u8; 64]]);
    }
}
