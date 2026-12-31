//! Bringing up a streaming session: capability negotiation and the handshake, then handing the
//! result to `pipeline`, which builds everything that decodes it.

use std::fmt::Write as _;
use std::net::ToSocketAddrs as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use punktfunk_core::client::NativeClient;
use punktfunk_core::config::{CompositorPref, Mode};
use punktfunk_core::quic;

use crate::core::caps::video_caps;
use crate::services::join::{join_with_timeout, SHUTDOWN_JOIN_TIMEOUT};
use crate::services::store::{CodecPref, GamepadType};
use crate::session::pipeline::{MediaParams, MediaPipeline};
use crate::session::StreamStats;

/// How long a codec ask waits for the first frame in the host's next codec.
const CODEC_ASK_WAIT: Duration = Duration::from_secs(3);

#[derive(Default)]
pub struct ConnectAttempt(std::sync::Mutex<AttemptState>);

#[derive(Default)]
struct AttemptState {
    cancelled: bool,
    media_started: bool,
}

impl ConnectAttempt {
    pub fn cancel(&self) -> Option<crate::platform::webos::ndl::LoadGuard> {
        let mut state = self.0.lock().expect("connect attempt poisoned");
        state.cancelled = true;
        // Network-only attempts cannot enter media after cancellation. Once media starts,
        // retain exclusion until cleanup; a timer cannot safely revoke NDL ownership.
        state.media_started.then(crate::platform::webos::ndl::suspend_loads)
    }

    fn enter_media(&self) -> Result<()> {
        let mut state = self.0.lock().expect("connect attempt poisoned");
        anyhow::ensure!(!state.cancelled, "connection cancelled");
        state.media_started = true;
        Ok(())
    }
}

pub struct Connected {
    pub client: Arc<NativeClient>,
    pub stop: Arc<AtomicBool>,
    pub(crate) input_state: Arc<std::sync::Mutex<crate::core::input::HeldInputs>>,
    /// Live pump counters for stats overlay; see `StreamStats`.
    pub stats: Arc<StreamStats>,
    /// The decode pipeline, reloaded on each format the host moves the stream to.
    media: Mutex<Media>,
    /// Where this session's audio actually ended up — the preference, resolved against what the
    /// load produced.
    pub audio_route: crate::services::store::AudioRoutePref,
    /// The rate to move the stream to, when it was dialled at another ([`ConnectParams::start_hz`],
    /// [`super::ahead`]).
    pub then_hz: Option<u32>,
}

/// The session's decode pipeline and what its next load needs.
struct Media {
    /// Kept so `shutdown()` can join its threads, and so the QUIC close frame goes out before
    /// exit. `None` once a reload failed.
    pipeline: Option<MediaPipeline>,
    params: MediaParams,
    /// When this session asked the host for another codec, until a load for it is up.
    asked: Option<Instant>,
    /// `CODEC_*` bits NDL failed on, so an ask never sends the host back to one.
    excluded: u8,
}

impl Connected {
    /// Stop and join threads, then drop `NativeClient`. Call `disconnect_quit()` first for
    /// graceful shutdown. Returns `false` if any step didn't finish within
    /// `SHUTDOWN_JOIN_TIMEOUT` — the caller must then skip `ndl::quit()`, since the thread
    /// still running may still be inside an NDL FFI call that a concurrent unload would race. A
    /// wedged video/audio/clock join additionally refuses new loads until it finishes — those three
    /// are the threads that touch NDL.
    pub fn shutdown(self) -> bool {
        self.stop.store(true, Ordering::Relaxed);
        let media = self.media.into_inner().unwrap_or_else(PoisonError::into_inner);
        let mut clean = media.pipeline.is_none_or(MediaPipeline::join);
        // `NativeClient::drop` joins its own QUIC-close worker thread internally — bound
        // that the same way, on its own thread, rather than blocking here directly. Doesn't
        // touch NDL, so a wedge here doesn't refuse it, only skips `ndl::quit()` this run.
        let client = self.client;
        clean &= join_with_timeout(
            std::thread::spawn(move || drop(client)),
            SHUTDOWN_JOIN_TIMEOUT,
            "client-drop",
            || (),
        );
        clean
    }

    /// Keeps NDL decoding across the host's format changes; the stream loop calls it every tick.
    /// Reloads on a frame in a new format or once black-frame insertion or the stream's rate needs another load, and asks the host for another codec when the decoder
    /// dies. `false` once the decoder is gone with nothing left to ask for.
    pub fn tend_media(&self) -> bool {
        let mut media = self.media.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(reformat) = media.pipeline.as_ref().map(MediaPipeline::take_reformat) else {
            return false;
        };
        if let Some(first) = reformat {
            tracing::info!(format = ?first.new_format, "reloading NDL");
            let old = media.pipeline.take().expect("the pipeline was just read");
            match old.rebuild(first, &media.params, &self.client, &self.stats) {
                Ok((pipeline, route)) => {
                    // ponytail: a plane that stops proving itself leaves offload audio silent
                    // until the next connect; the SDL route is picked once, at the stream start.
                    if route != self.audio_route {
                        tracing::warn!(?route, "NDL reload: the audio plane did not come back");
                    }
                    media.pipeline = Some(pipeline);
                    media.asked = None;
                    self.stats.decoder_dead.store(false, Ordering::Relaxed);
                }
                Err(e) => {
                    tracing::error!("NDL reload: {e:#}");
                    return false;
                }
            }
        }
        if !self.stats.decoder_dead.load(Ordering::Relaxed) {
            return true;
        }
        if let Some(asked) = media.asked {
            return self.client.codec_refused() == 0 && asked.elapsed() < CODEC_ASK_WAIT;
        }
        let codec = self.client.video_format().codec;
        media.excluded |= codec;
        if let Err(e) = self.client.request_codec_change(media.excluded) {
            tracing::debug!("no codec ask: {e:#}");
            return false;
        }
        tracing::warn!("NDL failed on codec 0x{codec:02x} — asking the host for another");
        media.asked = Some(Instant::now());
        true
    }

    /// [`Self::shutdown`], then the NDL unload unless a thread is wedged inside it.
    pub fn shutdown_and_quit(self) {
        if self.shutdown() {
            crate::platform::webos::ndl::quit();
        } else {
            tracing::warn!("session teardown timed out — skipping NDL unload for this run");
        }
    }
}

/// Everything [`connect`] needs from the chosen target and the user's settings.
///
/// A struct rather than a parameter list: every field comes from exactly those two places, and a
/// positional list of fifteen mostly-scalar arguments is one where a swapped pair still compiles.
pub struct ConnectParams {
    pub host: String,
    pub port: u16,
    /// Requested capture mode; the host clamps it and echoes the result in `client.mode()`.
    pub mode: Mode,
    /// Dial at this rate instead; the stream moves to `mode`'s once it shows a picture.
    pub start_hz: Option<u32>,
    /// What the stream may cost at `mode`'s rate.
    pub bitrate_kbps: u32,
    pub hdr_enabled: bool,
    /// Main10 at BT.709 without HDR. Subsumed by `hdr_enabled`.
    pub ten_bit_sdr: bool,
    pub audio_channels: u8,
    /// This client's TLS identity, `(cert_pem, key_pem)`.
    pub identity: (String, String),
    /// Trusted host fingerprint from a prior pairing; `None` = trust-on-first-use.
    pub pin: Option<[u8; 32]>,
    /// Game/app handle for the host to launch once the session is up.
    pub launch: Option<String>,
    /// Handshake budget.
    pub timeout: Duration,
    pub codec: CodecPref,
    /// Advisory: the host falls back to its own default when this one is unavailable.
    pub compositor: CompositorPref,
    pub gamepad_type: GamepadType,
    pub cursor_capture: bool,
    /// Pad-audio render bits (`session::pad_audio::CAP_*`); non-zero advertises
    /// `CLIENT_CAP_PAD_AUDIO`. The per-pad declaration rides the arrival, not the handshake.
    pub pad_audio_caps: u8,
    pub audio_route: crate::services::store::AudioRoutePref,
    pub present_priority: pf_client_core::trust::PresentPriority,
    /// The panel volume advertised to the host and used until host metadata arrives.
    pub display_hdr: quic::HdrMeta,
    /// The host profile to play as; `None` lets the host choose.
    pub profile: Option<String>,
    /// The role or monitor the preset asks the host for; `None` takes the host card's pick.
    pub screen_wish: Option<quic::v2::hello::ScreenWish>,
}

/// One `quic::CODEC_*` bit, or 0 where the preference names no single codec.
fn codec_bit(pref: CodecPref) -> u8 {
    match pref {
        CodecPref::Auto => 0,
        CodecPref::H264 => quic::CODEC_H264,
        CodecPref::Hevc => quic::CODEC_HEVC,
        CodecPref::Av1 => quic::CODEC_AV1,
    }
}

/// Bench: this file in the app directory holds the slices to ask for per H.264/HEVC picture. The
/// host then sends each slice as it leaves the encoder, not the whole picture at the end.
/// Absent or under 2 asks for one slice: not every TV decoder takes several.
const SLICES_FILE: &str = "/media/developer/apps/usr/palm/applications/io.unom.punktfunk.client-webos/slices";

/// The slices per picture to ask for, 0 to leave the host's single one.
fn slices_wanted() -> u8 {
    std::fs::read_to_string(SLICES_FILE).map_or(0, |content| slices_for(&content))
}

/// 32 is the most a host honours.
fn slices_for(content: &str) -> u8 {
    match content.trim().parse() {
        Ok(n @ 2..=32) => n,
        _ => 0,
    }
}

/// What this client advertises on the wire, clamped to what the TV can actually decode.
struct Negotiated {
    audio_channels: u8,
    /// `quic::VIDEO_CAP_*` bitfield.
    video_caps: u8,
    /// `quic::CODEC_*` bitfield: every codec this client can present.
    video_codecs: u8,
    /// A single `quic::CODEC_*` bit, or 0 for auto.
    preferred_codec: u8,
    display_hdr: Option<quic::HdrMeta>,
}

impl Negotiated {
    /// **The authoritative capability gate.** Codec, colour path and channel count are settled by
    /// the handshake, BEFORE any decoder opens, so a document carried over from a more capable TV
    /// must be clamped here and not merely hidden in the UI: HEVC negotiated onto an H.264-only
    /// decoder is a frozen black stream with no second chance once `Welcome` has resolved.
    fn clamp(params: &ConnectParams) -> Self {
        let caps = video_caps();
        // `params.audio_channels` is the user's PREFERENCE; this is where it becomes a width.
        // Only the static limits narrow it: what this client decodes and what the route carries.
        // Sound Out does not — webOS folds what its output can't pass (`ndl::log_audio_output`).
        let route_max = params.audio_route.max_channels(caps);
        let audio_channels = params.audio_channels.min(caps.max_channels).min(route_max);
        if audio_channels < params.audio_channels {
            // Names the limit that bound: "why is this stereo" is the question the log answers.
            let reason = if audio_channels == route_max {
                "the audio route carries no more"
            } else {
                "this client decodes no more"
            };
            tracing::info!(
                "audio: {} channel(s) requested, asking for {audio_channels} — {reason} \
                 (client {}, route {route_max})",
                params.audio_channels,
                caps.max_channels,
            );
        }
        let codecs = caps.codec_prefs();
        let codec_pref = if codecs.contains(&params.codec) {
            params.codec
        } else {
            codecs[0]
        };
        // Automatic still advertises HDR; `load_player` gates metadata on the negotiated codec.
        let hdr = params.hdr_enabled && caps.hdr && codec_pref.allows_ten_bit();
        // Same codec rule as HDR. NDL decodes Main10 from the SPS, and HDR metadata keys on the
        // host's colour, not the depth, so an SDR Main10 stream never flips the panel.
        let ten_bit_sdr = params.ten_bit_sdr && caps.h265 && codec_pref.allows_ten_bit();
        Self {
            audio_channels,
            video_caps: super::cipher::cipher_caps()
                | if hdr {
                    quic::VIDEO_CAP_10BIT | quic::VIDEO_CAP_HDR
                } else if ten_bit_sdr {
                    quic::VIDEO_CAP_10BIT
                } else {
                    0
                },
            // Advertised decode set folded from the one codec list (`codec_prefs`) so the host's
            // precedence ladder can never auto-pick a path this client can't present.
            video_codecs: codecs.iter().fold(0, |set, &pref| set | codec_bit(pref)),
            preferred_codec: codec_bit(codec_pref),
            // Core may replace this through `PUNKTFUNK_CLIENT_PEAK_NITS`; the host echoes that
            // effective volume on the metadata plane, so NDL converges after startup.
            display_hdr: hdr.then_some(params.display_hdr),
        }
    }
}

/// The stream rate the bitrate setting stands for.
const FULL_RATE_HZ: u32 = 120;

/// The bitrate to ask for on a stream of `hz`. The setting is what 120 pictures a second may cost;
/// a slower stream asks for its share, so a 60 fps game costs the same on a 60 Hz stream as on a
/// 120 Hz one, where the encoder already gives each picture a 120th. Automatic (0) stays so.
fn stream_bitrate_kbps(set: u32, hz: u32) -> u32 {
    if hz == 0 || hz >= FULL_RATE_HZ {
        return set;
    }
    u32::try_from(u64::from(set) * u64::from(hz) / u64::from(FULL_RATE_HZ)).unwrap_or(set)
}

/// The most to ask for at the full rate through a network adapter on USB 2.0. On a C1 with an
/// AX88179B, 220 and 225 Mbps lost no picture; 250 stalled 25 to 39 times a minute and lost some.
const USB2_FULL_RATE_KBPS: u32 = 220_000;

/// [`stream_bitrate_kbps`], held at [`USB2_FULL_RATE_KBPS`] where `usb2` says the way to the host
/// is such an adapter. Only for a stream meant to run at the full rate: a game held at 60
/// (`held`) puts half the bitrate on the wire. A slow game on a stream held here still gets its
/// bits back, from [`super::boost`]. `usb2` is asked only when the answer matters.
fn dial_bitrate_kbps(set: u32, hz: u32, held: bool, usb2: impl FnOnce() -> bool) -> u32 {
    let kbps = stream_bitrate_kbps(set, hz);
    if hz < FULL_RATE_HZ || held || kbps <= USB2_FULL_RATE_KBPS || !usb2() {
        return kbps;
    }
    tracing::info!("bitrate: {USB2_FULL_RATE_KBPS} kbps, not {kbps}: the network adapter is on USB 2.0");
    USB2_FULL_RATE_KBPS
}

/// Whether the stream reaches `host` through a network adapter on USB 2.0, by the route or over a
/// cable the route passes over. Core reports such an adapter under a gigabit, whatever its link.
fn over_usb2_adapter(host: &str, port: u16) -> bool {
    use punktfunk_core::transport::{ifinfo, IFACE_KIND_ETHERNET};
    let Some(to) = (host, port).to_socket_addrs().ok().and_then(|mut found| found.next()) else {
        return false;
    };
    let link = match ifinfo::wired_toward(to.ip()) {
        Some(wire) => ifinfo::link_facts(wire.addr.into()),
        None => ifinfo::local_link_facts(Some(to.ip())),
    };
    link.kind == IFACE_KIND_ETHERNET && (1..1_000).contains(&link.mbps)
}

/// Runs the handshake. Everything wire-facing has already been clamped by [`Negotiated::clamp`].
fn dial(params: &ConnectParams, negotiated: &Negotiated) -> Result<NativeClient> {
    let mode = Mode {
        refresh_hz: params.start_hz.unwrap_or(params.mode.refresh_hz),
        ..params.mode
    };
    let slices = slices_wanted();
    if slices > 0 {
        tracing::info!(slices, "video: asking for sliced pictures");
    }
    NativeClient::connect(punktfunk_core::client::ConnectParams {
        compositor: params.compositor,
        // Session-default pad kind; this client drives one pad (index 0), so it equals a
        // per-pad arrival and also reaches hosts without `HOST_CAP_GAMEPAD_STATE`.
        gamepad: params.gamepad_type.to_core(),
        bitrate_kbps: dial_bitrate_kbps(
            params.bitrate_kbps,
            params.mode.refresh_hz,
            params.start_hz.is_some(),
            || over_usb2_adapter(&params.host, params.port),
        ),
        video_caps: negotiated.video_caps | if slices > 0 { quic::VIDEO_CAP_MULTI_SLICE } else { 0 },
        slices,
        // Requested only: `AudioPlayer::new` is built from the RESOLVED `client.audio_channels`.
        audio_channels: negotiated.audio_channels,
        // libopus here decodes either coupling, and NDL's plane takes only this one. A host that
        // answers legacy is re-encoded (`session::audio`).
        audio_layout: punktfunk_core::audio::AudioLayout::Standard,
        video_codecs: negotiated.video_codecs,
        preferred_codec: negotiated.preferred_codec,
        display_hdr: negotiated.display_hdr,
        // See `store::Settings::cursor_capture` for the on/off split.
        client_caps: (if params.cursor_capture {
            0
        } else {
            quic::CLIENT_CAP_CURSOR
        }) | if params.pad_audio_caps != 0 {
            quic::CLIENT_CAP_PAD_AUDIO
        } else {
            0
        },
        // NDL takes complete AUs, so `frame_parts` stays off.
        // The stream loop reloads NDL on a frame in a new format (`Connected::tend_media`).
        rebuilds_decoder: true,
        launch: params.launch.clone(),
        pin: params.pin,
        identity: Some(params.identity.clone()),
        profile: params.profile.clone(),
        screen_wish: params.screen_wish.clone(),
        // LG's video path reads every stream as studio range, and NDL has no range to set.
        studio_range: true,
        studio_range_hdr: true,
        // Uncancelable: the connect has its own thread and the caller joins it.
        ..punktfunk_core::client::ConnectParams::new(&params.host, params.port, mode, params.timeout)
    })
    .context("connect")
}

/// The one line that says what the handshake actually settled on.
fn log_handshake(client: &NativeClient, negotiated: &Negotiated) {
    let fp_hex = client.host_fingerprint.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    });
    tracing::info!(
        "connected: codec={} (offered=0x{:02x} preferred=0x{:02x}) \
         compositor={:?} audio_ch={} audio_layout={} color={:?} wire_budget_kbps={} \
         decode_latency={} caps=0x{:02x} fp={fp_hex}",
        client.codec,
        negotiated.video_codecs,
        negotiated.preferred_codec,
        client.resolved_compositor,
        client.audio_channels,
        client.audio_layout,
        client.color,
        client.resolved_bitrate_kbps,
        client.wants_decode_latency(),
        negotiated.video_caps,
    );
}

/// Connects to a punktfunk host and starts the video pump thread.
///
/// Blocks until the handshake completes or `params.timeout` elapses. NDL manages its own
/// punch-through area natively (see [`crate::platform::webos::ndl`]'s module docs), so no
/// display geometry is needed here.
pub fn connect(params: &ConnectParams, attempt: &ConnectAttempt) -> Result<Connected> {
    // Fails before touching the network: a full handshake would only end in `NdlVideo::load()`
    // rejecting the same gate, or hanging in it, while the host holds a session for us. The role
    // goes first: a stale role is what wedges NDL, and only its message names the fix.
    crate::platform::webos::ndl::ensure_media_role()?;
    crate::platform::webos::ndl::ensure_not_poisoned()?;
    let negotiated = Negotiated::clamp(params);
    let client = Arc::new(dial(params, &negotiated)?);
    log_handshake(&client, &negotiated);

    let stop = Arc::new(AtomicBool::new(false));
    let stats = Arc::new(StreamStats::default());
    // Spawns the decode threads; fails atomically if any setup step fails.
    let media = attempt.enter_media().and_then(|()| {
        // Here, right before the load, not at the clamp: the query needs NDL initialised, and an
        // init with no load behind it — a dial that fails, a launch cancelled mid-handshake —
        // would leave NDL warm for the next session's load (docs/NOTES.md: init stays lazy).
        if negotiated.audio_channels > 2 {
            crate::platform::webos::ndl::log_audio_output();
        }
        MediaPipeline::build(&MediaParams::of(params), &client, &stats, None)
    });
    let (pipeline, route) = match media {
        Ok(built) => built,
        Err(e) => {
            // Past the handshake the host holds a session (and may have launched a game) for
            // us: end it deliberately rather than leave it lingering for a stream that isn't
            // coming — the same teardown `PendingConnect`'s drop gives a connect that finished.
            client.disconnect_quit();
            crate::platform::webos::ndl::quit_after_failed_connect();
            return Err(e);
        }
    };

    let hevc = client.video_format().codec == punktfunk_core::quic::CODEC_HEVC;
    Ok(Connected {
        client,
        stop,
        input_state: Arc::default(),
        stats,
        // A reload asks for the route this load settled on: see `MediaPipeline::rebuild`.
        media: Mutex::new(Media {
            pipeline: Some(pipeline),
            params: MediaParams {
                audio_route: route,
                ..MediaParams::of(params)
            },
            asked: None,
            excluded: 0,
        }),
        audio_route: route,
        then_hz: match params.start_hz {
            Some(_) => Some(params.mode.refresh_hz),
            // Only H.265 has its header put back to the plain rate (`stage::plain_rate`).
            None if hevc => super::ahead::then_hz(params.mode.refresh_hz),
            None => None,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::caps::VideoCaps;

    #[test]
    fn slices_are_asked_for_only_past_one() {
        assert_eq!(slices_for("4\n"), 4);
        assert_eq!(slices_for("32"), 32);
        for none in ["", "0", "1", "33", "-4", "x"] {
            assert_eq!(slices_for(none), 0, "{none:?}");
        }
    }

    #[test]
    fn a_slower_stream_asks_for_its_share_of_the_bitrate() {
        assert_eq!(stream_bitrate_kbps(250_000, 120), 250_000);
        assert_eq!(stream_bitrate_kbps(250_000, 60), 125_000);
        assert_eq!(stream_bitrate_kbps(250_000, 144), 250_000);
        assert_eq!(stream_bitrate_kbps(0, 60), 0, "Automatic");
        assert_eq!(stream_bitrate_kbps(250_000, 0), 250_000, "unknown rate");
    }

    #[test]
    fn only_a_full_rate_stream_over_usb2_is_held() {
        let unasked = || -> bool { panic!("the link does not matter here") };
        assert_eq!(dial_bitrate_kbps(250_000, 120, false, || true), 220_000);
        assert_eq!(dial_bitrate_kbps(250_000, 120, false, || false), 250_000);
        assert_eq!(
            dial_bitrate_kbps(250_000, 120, true, unasked),
            250_000,
            "a game held at 60"
        );
        assert_eq!(dial_bitrate_kbps(250_000, 60, false, unasked), 125_000);
        assert_eq!(
            dial_bitrate_kbps(500_000, 60, false, unasked),
            250_000,
            "a 60 Hz stream"
        );
        assert_eq!(dial_bitrate_kbps(200_000, 120, false, unasked), 200_000, "never raised");
        assert_eq!(dial_bitrate_kbps(0, 120, false, unasked), 0, "Automatic");
    }

    #[test]
    fn av1_is_offered_only_beside_hevc() {
        let set = |caps: VideoCaps| caps.codec_prefs().iter().fold(0, |s, &p| s | codec_bit(p));
        assert_eq!(
            set(VideoCaps::FULL),
            quic::CODEC_H264 | quic::CODEC_HEVC | quic::CODEC_AV1
        );
        assert_eq!(set(VideoCaps::H264_SDR), quic::CODEC_H264);
    }
}
