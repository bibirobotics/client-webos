//! The threads that drain the transport into the pipeline: access units into the video stage,
//! packets into the audio stage. Everything wire-shaped lives here and nothing else — what a
//! delivery MEANS is the stages' business.

use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use punktfunk_core::client::{AudioPacket, Decoded, NativeClient};
use punktfunk_core::reanchor::{AnchorEvidence, LocalRecovery};
use punktfunk_core::PunktfunkError;

use crate::platform::webos::device::{self, NdlGeneration};
use crate::platform::webos::ndl;
use crate::platform::webos::video_open::{self, Opening};
use crate::services::join::{join_with_timeout, SHUTDOWN_JOIN_TIMEOUT};
use crate::session::ahead::plain_hz;
use crate::session::audio::AudioStage;
use crate::session::boost::Boost;
use crate::session::late::{Arrival, LateLog};
use crate::session::stage::{alternates_at, opens_on_idr, SinkResult, VideoStage, WireFrame};
use crate::session::timeline::{CadenceTrace, Deltas};
use crate::session::StreamStats;

/// Longest a `next_frame` call parks before the loop re-checks `stop`.
const FRAME_WAIT: Duration = Duration::from_millis(500);
/// Pump liveness check cadence; refreshes overlay backlog and logs "nothing arriving".
const HEARTBEAT: Duration = Duration::from_secs(2);
/// Cadence for verbose heartbeat detail logging (trend line).
const VIDEO_LOG_INTERVAL: Duration = Duration::from_secs(15);

/// Now on the clock `Frame::pts_ns` is stamped against — Unix-epoch ns, `CLOCK_REALTIME` — which
/// is what core's HUD differences a capture time with. A monotonic stamp would read as nonsense.
fn realtime_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

/// A stamp that fires once per `interval` and re-arms itself.
struct Tick {
    interval: Duration,
    last: Instant,
}

impl Tick {
    fn new(interval: Duration) -> Self {
        Self {
            interval,
            last: Instant::now(),
        }
    }

    /// Elapsed span when due; allows reporting actual window coverage vs. nominal interval.
    fn due(&mut self) -> Option<Duration> {
        let elapsed = self.last.elapsed();
        if elapsed < self.interval {
            return None;
        }
        self.last = Instant::now();
        Some(elapsed)
    }
}

/// Spacing of the keyframe asks while a reload waits for one.
const RELOAD_ASK_INTERVAL: Duration = Duration::from_secs(1);

/// How long after a load's first pictures the TV has logged how it opened. It takes 0.1 s.
const OPENING_SETTLE: Duration = Duration::from_millis(500);
/// Reloads spent on early openings within [`REOPEN_SPAN`]: past them the picture stays as it is
/// rather than be cut again.
const REOPENS: u32 = 3;
const REOPEN_SPAN: Duration = Duration::from_secs(30);

/// Counts reloads across loads: when the last one was, and how many led to it.
struct Reopens(Option<(Instant, u32)>);

impl Reopens {
    /// Whether one more is allowed at `now`; it counts if so.
    fn allow(&mut self, now: Instant) -> bool {
        let spent = match self.0 {
            Some((last, spent)) if now.saturating_duration_since(last) < REOPEN_SPAN => spent,
            _ => 0,
        };
        if spent >= REOPENS {
            return false;
        }
        self.0 = Some((now, spent + 1));
        true
    }
}

static REOPENED: Mutex<Reopens> = Mutex::new(Reopens(None));

/// Looks once, off the video thread, at how the TV opened this load ([`video_open`]).
#[derive(Default)]
struct OpeningCheck {
    since: Option<Instant>,
    looked: bool,
    /// Set by the look when this load is to be done again.
    reopen: Arc<AtomicBool>,
}

impl OpeningCheck {
    /// Called for each picture; `true` once the load is known to need another.
    fn reopen(&mut self) -> bool {
        if self.looked {
            return self.reopen.load(Ordering::Relaxed);
        }
        if self.since.get_or_insert_with(Instant::now).elapsed() < OPENING_SETTLE {
            return false;
        }
        self.looked = true;
        let reopen = self.reopen.clone();
        let look = move || match video_open::last_opening() {
            Some(Opening::Early) => {
                let again = REOPENED
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .allow(Instant::now());
                tracing::warn!(again, "the TV opened its video output before its decoder");
                reopen.store(again, Ordering::Relaxed);
            }
            opening => tracing::info!(?opening, "TV video output"),
        };
        if let Err(e) = std::thread::Builder::new()
            .name("punktfunk-webos-opening".into())
            .spawn(look)
        {
            tracing::warn!("spawn opening check: {e}");
        }
        false
    }
}

/// What only a load can set, as this one has it: a change mid-stream reloads the decoder.
///
/// - NDL's drop threshold: black-frame insertion needs its own (`ndl::drop_threshold`).
/// - The stream's rate: a v2 decoder loaded on a 60 Hz stream and then fed 120 Hz stutters on a C1
///   until it is loaded again, though the TV reports 120 Hz either way.
/// - The TV's own output, which now and then opens wrong for a rate above 60 ([`OpeningCheck`]).
pub(super) struct Threshold {
    black_frames: bool,
    loaded: Option<i32>,
    /// The stream's rate when last looked at, and the one the load opened on.
    hz: u32,
    loaded_hz: u32,
    /// The load has another threshold or rate than wanted.
    stale: bool,
    /// When a keyframe was last asked for, while the load is the wrong one.
    asked: Option<Instant>,
    /// Only where a wrong opening shows and a reload can mend it.
    opening: Option<OpeningCheck>,
}

impl Threshold {
    /// The one a load of the live format wants now.
    pub(super) fn wanted(client: &NativeClient) -> Self {
        let black_frames = Self::black_frames(client);
        let hz = plain_hz(client.mode().refresh_hz);
        Self {
            black_frames,
            loaded: ndl::drop_threshold(black_frames),
            hz,
            loaded_hz: hz,
            stale: false,
            asked: None,
            opening: (hz > 60 && Self::reloads(client)).then(OpeningCheck::default),
        }
    }

    pub(super) fn loaded(&self) -> Option<i32> {
        self.loaded
    }

    /// Insertion writes H.265 only, and only v2 has a threshold.
    fn black_frames(client: &NativeClient) -> bool {
        Self::reloads(client) && alternates_at(plain_hz(client.mode().refresh_hz))
    }

    /// Whether a load of the live format can be told to end: on v2, at an H.265 keyframe, the only
    /// one [`opens_on_idr`] knows.
    fn reloads(client: &NativeClient) -> bool {
        client.video_format().codec == punktfunk_core::quic::CODEC_HEVC
            && matches!(device::ndl_generation(), NdlGeneration::V2)
    }

    /// Whether to end the load on `frame`: insertion changed, the threshold with it, or the rate did,
    /// and a new load can start here. Asks for the keyframe it needs until then.
    fn reload_on(&mut self, client: &NativeClient, frame: &punktfunk_core::session::Frame) -> bool {
        let black_frames = Self::black_frames(client);
        let hz = plain_hz(client.mode().refresh_hz);
        if black_frames != self.black_frames || hz != self.hz {
            self.black_frames = black_frames;
            self.hz = hz;
            let wanted = ndl::drop_threshold(black_frames);
            // Back to what is loaded before the keyframe came: nothing to do.
            self.asked = None;
            self.stale = wanted != self.loaded || (hz != self.loaded_hz && Self::reloads(client));
        }
        let reopen = self.opening.as_mut().is_some_and(OpeningCheck::reopen);
        if !self.stale && !reopen {
            return false;
        }
        if frame.part.is_none_or(|part| part.first) && opens_on_idr(&frame.data) {
            return true;
        }
        if self.asked.is_none_or(|at| at.elapsed() >= RELOAD_ASK_INTERVAL) {
            self.asked = Some(Instant::now());
            if let Err(e) = client.request_keyframe() {
                tracing::warn!("request_keyframe: {e:#}");
            }
        }
        false
    }
}

/// Drives the video thread: transport → [`VideoStage`], plus the counters, the reports core's
/// loss recovery runs on, and the HDR side-channel that rides the same loop.
struct VideoPump {
    client: Arc<NativeClient>,
    stage: VideoStage,
    stats: Arc<StreamStats>,
    /// Core's shared HUD, held rather than fetched per frame. Its endpoint on this client is the
    /// submit to NDL: nothing past that call — decode, present, panel — is observable from the
    /// app, so the capture-to-decoded figure is a lower bound on glass latency, never an estimate
    /// of it.
    hud: Arc<punktfunk_core::hud::Stats>,
    /// Whether to drain host HDR metadata (false for SDR or H.264).
    is_hdr: bool,
    /// True when real audio rides the NDL plane; false when the plane is left on its prime, or there
    /// is none.
    audio_rides_plane: bool,
    /// The pipeline's frame between loads — see `MediaPipeline`'s `reformat` field.
    reformat: Arc<Mutex<Option<punktfunk_core::session::Frame>>>,
    threshold: Threshold,
    boost: Boost,
    /// The rate the stage paces for — compared against `client.mode()` on every frame.
    stream_hz: u32,
    /// The AU core refused last: its later pieces are dropped with its head.
    refused: Option<u32>,
    late: LateLog,
    heartbeat: Tick,
    video_log: Tick,
    /// Session totals as of the last heartbeat, so the line can report this window's change.
    last_dropped: u64,
    last_holds: u64,
    last_held: Duration,
}

impl VideoPump {
    fn new(
        client: Arc<NativeClient>,
        stage: VideoStage,
        stats: Arc<StreamStats>,
        is_hdr: bool,
        audio_rides_plane: bool,
        reformat: Arc<Mutex<Option<punktfunk_core::session::Frame>>>,
        threshold: Threshold,
    ) -> Self {
        let last_dropped = client.frames_dropped();
        // `StreamStats` derives `Default`, and 0 is a legitimate slack reading — so the sentinel
        // has to be written before the first heartbeat, or the overlay shows a fabricated
        // `slack +0.0 ms` for the two seconds it takes one to arrive.
        stats.pacing_min_slack_us.store(i32::MIN, Ordering::Relaxed);
        let hud = client.hud_shared();
        let stream_hz = plain_hz(client.mode().refresh_hz);
        Self {
            stream_hz,
            client,
            stage,
            stats,
            hud,
            is_hdr,
            audio_rides_plane,
            reformat,
            threshold,
            boost: Boost::default(),
            refused: None,
            late: LateLog::default(),
            heartbeat: Tick::new(HEARTBEAT),
            video_log: Tick::new(VIDEO_LOG_INTERVAL),
            // Read at the start: the first window covers the pump's own run, not every drop
            // the host made while NDL was still loading.
            last_dropped,
            last_holds: 0,
            last_held: Duration::ZERO,
        }
    }

    fn run(&mut self, stop: &AtomicBool) {
        let first = self.reformat.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(frame) = first {
            self.on_frame(&frame);
        }
        while !stop.load(Ordering::Relaxed) {
            // Bench black-frame insertion: the wait ends when the next filler picture is due.
            let mut wait = FRAME_WAIT;
            if let Some(at) = self.stage.filler_due() {
                let left = at.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    self.stage.feed_filler();
                }
                if let Some(at) = self.stage.filler_due() {
                    wait = at.saturating_duration_since(Instant::now()).min(FRAME_WAIT);
                }
            }
            let timed = wait < FRAME_WAIT;
            match self.client.next_frame(wait) {
                // This load decodes one format; the stream loop reloads NDL for the next one.
                Ok(frame) if frame.new_format.is_some() => {
                    tracing::info!("video pump ending: the host changed the stream format");
                    *self.reformat.lock().unwrap_or_else(PoisonError::into_inner) = Some(frame);
                    break;
                }
                Ok(frame) if self.threshold.reload_on(&self.client, &frame) => {
                    tracing::info!(
                        "video pump ending: another drop threshold or stream rate than the load's, or an early opening"
                    );
                    *self.reformat.lock().unwrap_or_else(PoisonError::into_inner) = Some(frame);
                    break;
                }
                Ok(frame) => self.on_frame(&frame),
                // Woken for a filler picture, not idle: the next turn feeds it.
                Err(PunktfunkError::NoFrame) if timed => {}
                // The SAME heartbeat as the frame path, not a second consumer of the tick: this
                // arm used to swallow the fire and print only the idle line, so an idle stretch
                // published nothing and left the cadence window accumulating across it — the next
                // window then covered far more than the interval it claimed.
                Err(PunktfunkError::NoFrame) => self.heartbeat(true),
                // A teardown the user asked for reaches both pumps as `Closed`, so it is not an
                // error in either — the audio pump already logged it at INFO.
                Err(PunktfunkError::Closed) => {
                    tracing::info!("video pump ending: session closed");
                    break;
                }
                Err(e) => {
                    tracing::error!("video pump: {e:#}");
                    break;
                }
            }
            self.forward_hdr_meta();
            // The connector matches each 0xCF timing to its frame for the overlay. Drained here
            // so the bounded plane never fills.
            while let Ok(timing) = self.client.next_host_timing(Duration::ZERO) {
                self.late.timed(timing, self.client.clock_offset_now_ns());
            }
        }
        // This decoder reports no more: a freeze left up would ask for a keyframe every half
        // second through the reload.
        self.client.recovery_reset();
    }

    /// Pictures the decoder took this session: the heartbeat log's figure.
    fn frames(&self) -> u64 {
        self.stage.frames()
    }

    fn on_frame(&mut self, frame: &punktfunk_core::session::Frame) {
        if frame.part.is_none_or(|part| part.last) {
            self.late.arrived(Arrival {
                index: frame.frame_index,
                pts_ns: frame.pts_ns,
                received_ns: frame.received_ns,
                taken_ns: realtime_ns(),
            });
        }
        // Core hears of each AU once, on its head: slice-progressive pieces repeat the index.
        // It asks the host to repair a gap, and refuses an AU that arrives behind a newer one:
        // NDL would apply its reference set after the newer picture's and evict that picture.
        let arrival = frame
            .part
            .is_none_or(|part| part.first)
            .then(|| self.client.recovery_on_au(frame.frame_index, frame.complete, 0));
        if let Some(arrival) = arrival {
            self.refused = (!arrival.admit).then_some(frame.frame_index);
            if !arrival.admit {
                tracing::info!("late frame {} dropped: a newer one came first", frame.frame_index);
            }
        }
        if self.refused == Some(frame.frame_index) {
            return;
        }
        let gap = arrival.map_or(0, |arrival| arrival.gap);
        if gap > 0 {
            tracing::warn!("loss: {gap} frame(s) ahead of frame {}", frame.frame_index);
        }
        // Core points `mode()` at a delivered switch before that switch's first frame reaches us.
        let hz = plain_hz(self.client.mode().refresh_hz);
        if hz != self.stream_hz {
            self.stream_hz = hz;
            self.stage.set_stream_hz(hz, self.audio_rides_plane);
        }
        // Automatic is the core controller's: it wants decode reports, a set bitrate does not.
        if frame.part.is_none_or(|part| part.first) && !self.client.wants_decode_latency() {
            let set = self.client.resolved_bitrate_kbps;
            let live = self.client.current_bitrate_kbps();
            if let Some(kbps) = self.boost.on_picture(frame.pts_ns, hz, set, live) {
                tracing::info!("bitrate: asking for {kbps} kbps (set {set}, live {live})");
                if let Err(e) = self.client.request_bitrate(kbps) {
                    tracing::warn!("request_bitrate: {e:#}");
                }
            }
        }
        // Everything wire-shaped, and nothing else: whether this delivery is decodable at all,
        // and how one AU's pieces fit together, is the stage's bookkeeping.
        let wire = WireFrame {
            data: &frame.data,
            pts_ns: frame.pts_ns,
            received_ns: frame.received_ns,
            index: frame.frame_index,
            part: frame.part,
            flags: frame.flags,
            gap,
        };
        match self.stage.submit(&wire) {
            SinkResult::Presented { decode_us } => {
                if let Some(us) = decode_us {
                    self.client.report_decode_us(us);
                }
                // Once per picture: a slice-progressive piece is not a frame.
                if frame.part.is_none_or(|part| part.last) {
                    self.hud.note_decoded(frame.pts_ns, realtime_ns());
                    // NDL has already shown it, so core's freeze hides nothing here: it keeps
                    // damaged frames unacknowledged and times the asks until this lifts it.
                    self.client.recovery_on_decoded(Decoded {
                        flags: frame.flags,
                        keyframe: false,
                        evidence: AnchorEvidence::Unavailable,
                        local: LocalRecovery::NONE,
                        decode_order: None,
                    });
                }
            }
            SinkResult::Held => {}
            SinkResult::NeedKeyframe => {
                if let Err(e) = self.client.request_keyframe() {
                    tracing::warn!("request_keyframe: {e:#}");
                }
            }
            // Nothing in this loop can revive the decoder: the load is gone. The stream loop asks
            // the host for another codec and reloads NDL for it, or ends the session.
            SinkResult::Dead => {
                // Once, not per frame: the stream loop needs a poll or two to notice, and the
                // stage answers `Dead` to every delivery in the meantime.
                if !self.stats.decoder_dead.swap(true, Ordering::Relaxed) {
                    tracing::error!("decoder failed for good — ending the session");
                }
            }
        }
        // After the feed: the backlog query is an NDL FFI call and the heartbeat formats the
        // window's lines, so either one ahead of `submit` delays that frame's release to NDL.
        self.stage.sample_backlog();
        self.heartbeat(false);
    }

    /// Close the measurement window: take-and-re-arm all figures and difference all session counters
    /// in one place. Called once per heartbeat before listener check. Dropping the return resets accumulators.
    fn close_window(&mut self) -> WindowFigures {
        let dropped = self.client.frames_dropped();
        let (holds, held) = self.stage.hold_totals();
        let figures = WindowFigures {
            dropped: dropped.saturating_sub(self.last_dropped),
            holds: holds.saturating_sub(self.last_holds),
            held: held.saturating_sub(self.last_held),
            // A minimum rather than a mean, so one bad frame stays visible.
            min_slack_us: self.stage.take_pacing_slack_us(),
            cadence: self.stage.take_cadence_trace(),
        };
        self.last_dropped = dropped;
        self.last_holds = holds;
        self.last_held = held;
        figures
    }

    /// Refresh overlay backlog; log pump state on slower cadence. Close the window regardless,
    /// so the next one starts clean. Backlog is the sampler's last reading, not a fresh NDL query.
    fn heartbeat(&mut self, idle: bool) {
        let Some(window) = self.heartbeat.due() else {
            return;
        };
        if idle {
            // This arm says "nothing is arriving at all", which is a different fault from
            // "arriving but not presenting".
            tracing::info!("video: {} frames (idle)", self.frames());
        }
        // Latch for feed path (field read, not atomic per AU). Takes effect within one heartbeat.
        let overlay = self.stats.wants_diagnostics();
        // DEBUG level runs on real deploys; latch ensures `timed`-gated figures populate.
        let tracing_stats = tracing::enabled!(tracing::Level::DEBUG);
        self.stage.set_diagnostics(overlay || tracing_stats);
        // ⚠ Pacing lines print EVERY heartbeat (not on `video_log`'s slower tick). Take-and-re-arm
        // figures must happen here; slower cadence would silently skip windows. Heartbeat is the window.
        let log_due = self.video_log.due().is_some() && tracing::enabled!(tracing::Level::TRACE);
        // Close window before early return so unread heartbeats still reset figures.
        let window_figures = self.close_window();
        if !overlay && !tracing_stats {
            return;
        }
        let WindowFigures {
            dropped: dropped_window,
            holds: holds_window,
            held: held_window,
            min_slack_us,
            cadence,
        } = window_figures;
        let backlog = self.stage.backlog_depth();
        let pacing = self.stage.pacing_health();
        let plane_lead = self.stage.audio_plane_lead_ms();
        // Difference here: both halves in hand, one clock apart by construction.
        let av_offset = self
            .audio_rides_plane
            .then(|| plane_lead.map(|lead| lead - pacing.cushion_ns / 1_000_000))
            .flatten();
        self.stats
            .render_backlog
            .store(backlog.unwrap_or(-1), Ordering::Relaxed);
        self.stats.pacing_jitter_us.store(
            u32::try_from(pacing.jitter_ns.max(0) / 1_000).unwrap_or(u32::MAX),
            Ordering::Relaxed,
        );
        self.stats.pacing_late.store(pacing.late_stamps, Ordering::Relaxed);
        self.stats.pacing_cushion_us.store(
            u32::try_from(pacing.cushion_ns.max(0) / 1_000).unwrap_or(u32::MAX),
            Ordering::Relaxed,
        );
        self.stats
            .pacing_min_slack_us
            .store(min_slack_us.unwrap_or(i32::MIN), Ordering::Relaxed);
        let publish = |cell: &AtomicI32, ms: Option<i64>| {
            if let Some(ms) = ms {
                cell.store(i32::try_from(ms).unwrap_or(i32::MAX), Ordering::Relaxed);
            }
        };
        publish(&self.stats.audio_plane_lead_ms, plane_lead);
        publish(&self.stats.av_offset_ms, av_offset);
        // ⚠ **These are the OVERLAY's figures, and the overlay is where they belong** — everything
        // here is live on the stats overlay. Two lines are at DEBUG anyway, because the pacing
        // baseline has to be capturable off a normal deploy and is read as one window. The
        // per-frame video dump, which is what actually buries the events worth reading, stays at
        // TRACE.
        if tracing_stats {
            // Neither counter measures on-glass cadence; final submission includes AU tail and FFI waits.
            tracing::debug!(
                "pacing[{:.1}s]: late_stamp={}/{} late_submit={}/{} au_span={:.1}ms now(jitter={:.1}ms cushion={:.1}ms) reanchors={} av={} min_slack={} stamp_slack={}",
                window.as_secs_f32(),
                cadence.late_stamps,
                cadence.mapped,
                cadence.late_submissions,
                cadence.submissions,
                // Paired per picture: mapping to completed submission, the window's worst.
                f64::from(cadence.max_au_span_us) / 1000.0,
                pacing.jitter_ns as f64 / 1e6,
                pacing.cushion_ns as f64 / 1e6,
                pacing.reanchors,
                av_offset.map_or_else(|| "n/a".to_string(), |ms| format!("{ms}ms")),
                // Persistently negative here, while `jitter` stays healthy, is the signature of a
                // large AU finishing against a deadline its first piece set.
                min_slack_us.map_or_else(|| "n/a".to_string(), |us| format!("{:.1}ms", f64::from(us) / 1000.0)),
                // How deep the arrival tail ran past the cushion — the figure that sizes one.
                cadence
                    .min_stamp_slack_us
                    .map_or_else(|| "n/a".to_string(), |us| format!("{:.1}ms", f64::from(us) / 1000.0)),
            );
            // The hold is what a late picture has in hand before it misses its refresh.
            tracing::debug!(
                "trips[{:.1}s]: {} hold={}us feed={}us",
                window.as_secs_f32(),
                self.late.take_line(),
                self.stats.vsync_hold_us.load(Ordering::Relaxed),
                self.stats.feed_us.load(Ordering::Relaxed),
            );
            // Plan §4 step 1's baseline, in one line: the cadence the mapping was handed, what it
            // produced, and what NDL received. `src` irregular with `out` matching it is the source;
            // `out` irregular where `src` is clean is ours. Events are apart from the deltas because
            // a gap or a repeat is not a short frame.
            tracing::debug!(
                "cadence[{:.1}s]: src={} due={} assigned={} repeats={} regressions={} gaps={} grid_clamps={}",
                window.as_secs_f32(),
                fmt_deltas(&cadence.source),
                fmt_deltas(&cadence.due),
                fmt_deltas(&cadence.assigned),
                cadence.repeats,
                cadence.regressions,
                cadence.gaps,
                cadence.grid_clamps,
            );
            // On the SAME 2s window as the cadence above, because that is how a stutter report is
            // read: a plane lead sagging towards zero is what NDL stops pacing the picture on
            // (docs/NOTES.md § "NDL's audio plane"), and a hold or a backlog says the gap in the
            // cadence was ours rather than the source's.
            // `holds`/`held`/`dropped` cover the window; `backlog` and `plane_lead` are SNAPSHOTS
            // read at this instant and say nothing about what happened between two of them — a
            // plane lead that dipped and recovered is invisible here. Labelled so, because the
            // difference is exactly what an earlier read of these lines got wrong.
            tracing::debug!(
                "feed[{:.1}s]: holds={} held={:.0}ms dropped={} now(backlog={} plane_lead={})",
                window.as_secs_f32(),
                holds_window,
                held_window.as_secs_f32() * 1000.0,
                dropped_window,
                backlog.map_or_else(|| "n/a".to_string(), |b| b.to_string()),
                plane_lead.map_or_else(|| "n/a".to_string(), |ms| format!("{ms}ms")),
            );
        }
        if log_due {
            tracing::trace!(
                "video: {} frames, parts={}",
                self.frames(),
                // Against `frames`: 0 means slice-progressive delivery never fired on this mode
                // (core emits early parts only for an AU spanning more than one FEC block), so the
                // whole lever is inert here and its copy cost is not being paid either.
                self.stage.parts_fed(),
            );
        }
    }

    /// Hands the decoder any per-content HDR mastering metadata the host has sent.
    fn forward_hdr_meta(&mut self) {
        if !self.is_hdr {
            return;
        }
        // Collapse startup/keyframe repeats to the newest value. Applying an older queued value
        // first can delay a genuine mastering change by several frames.
        let mut latest = None;
        while let Ok(meta) = self.client.next_hdr_meta(Duration::ZERO) {
            latest = Some(meta);
        }
        let Some(meta) = latest else {
            return;
        };
        tracing::info!(
            "HDR metadata received: primaries={:?} white={:?} max_dml={} min_dml={} max_cll={} max_fall={}",
            meta.display_primaries,
            meta.white_point,
            meta.max_display_mastering_luminance,
            meta.min_display_mastering_luminance,
            meta.max_cll,
            meta.max_fall,
        );
        if let Err(e) = self.stage.set_color_info(Some(&meta), self.client.video_format().color) {
            tracing::warn!("NDL set_color_info: {e:#}");
        }
    }
}

/// The video thread's body: feed the frame `reformat` holds, then pump until `stop` or a frame
/// in a new format. Owns all `Arc`s, keeping client and stats alive.
#[allow(clippy::needless_pass_by_value)]
#[allow(clippy::too_many_arguments)]
pub(super) fn video_pump(
    client: Arc<NativeClient>,
    stage: VideoStage,
    reformat: Arc<Mutex<Option<punktfunk_core::session::Frame>>>,
    stop: Arc<AtomicBool>,
    stats: Arc<StreamStats>,
    is_hdr: bool,
    audio_rides_plane: bool,
    threshold: Threshold,
) {
    VideoPump::new(client, stage, stats, is_hdr, audio_rides_plane, reformat, threshold).run(&stop);
}

/// How long an audio drain parks on an empty plane before re-checking `stop`.
const AUDIO_WAIT: Duration = Duration::from_millis(100);

/// Shared body of both audio threads: pull packets, hand each to `play`, exit on `stop` or closed plane.
///
/// Dedicated thread per core's contract (packets arrive every 5 ms); avoids stalls from
/// video pump blocking or main-loop rasterizer contention. Pull methods are one-thread-per-plane safe.
fn audio_drain(client: &NativeClient, stop: &AtomicBool, what: &str, mut play: impl FnMut(&AudioPacket)) {
    while !stop.load(Ordering::Relaxed) {
        match client.next_audio(AUDIO_WAIT) {
            Ok(packet) => play(&packet),
            Err(PunktfunkError::NoFrame) => {}
            Err(e) => {
                tracing::info!("{what} ending: {e:#}");
                break;
            }
        }
    }
}

/// The one audio pump: every route, every format.
///
/// Which sink it feeds is the route (`core::model::AudioRoutePref`), and what the sink takes is
/// the sink's own business ([`AudioStage`]) — this loop is blind to both.
///
/// Teardown safety on the plane routes: the stage holds an `Arc` of the plane, which is the same
/// handle as the video load, so the process-global NDL unload in `NdlVideo::drop` cannot run until
/// this thread has exited — a feed can never race the unload, whichever thread
/// `Connected::shutdown` happens to join first.
pub(super) fn audio_pump(client: &NativeClient, stage: &mut AudioStage, stop: &AtomicBool) {
    let what = stage.sink_name();
    let mut packets: u32 = 0;
    // Consecutive refused packets. Logged once per run rather than per packet: a decoder that is
    // gone for good (`ndl::fatal`) refuses every one, 200 a second, until the video pump notices.
    let mut failing: u32 = 0;
    audio_drain(client, stop, what, |packet| {
        if let Err(e) = stage.play(packet.seq, packet.pts_ns, &packet.data) {
            if failing == 0 {
                tracing::warn!("audio error (seq {}): {e:#}", packet.seq);
            }
            failing = failing.saturating_add(1);
            return;
        }
        if failing > 0 {
            tracing::warn!("audio: playing again after {failing} refused packet(s)");
            failing = 0;
        }
        packets = packets.wrapping_add(1);
        // ~15s, matching the video heartbeat (packets are 5ms each).
        if packets % 3_000 == 0 {
            tracing::debug!(
                "audio: {what}, depth={}, peak={:.4}",
                stage
                    .depth_ms()
                    .map_or_else(|| "n/a".to_string(), |ms| format!("{ms}ms")),
                stage.peak().unwrap_or(0.0),
            );
        }
    });
}

/// Spawns the audio thread feeding `stage`'s sink: the SDL device on the software route, the NDL
/// plane on offload (`MediaPipeline::build`).
pub fn spawn_audio_feed(
    client: Arc<NativeClient>,
    mut stage: AudioStage,
    stop: Arc<AtomicBool>,
) -> Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("punktfunk-webos-audio".into())
        .spawn(move || audio_pump(&client, &mut stage, &stop))
        .context("spawn audio thread")
}

/// Joins audio thread with standard teardown timeout. SDL route only; no `ndl::poison()` needed.
pub fn join_audio_feed(handle: std::thread::JoinHandle<()>) -> bool {
    join_with_timeout(handle, SHUTDOWN_JOIN_TIMEOUT, "audio-feed", || ())
}

/// One cadence series for the heartbeat: how many intervals, which way they ran, how irregular they
/// were, and the extremes. `n=0` means the series never advanced in this window.
fn fmt_deltas(d: &Deltas) -> String {
    if d.n == 0 {
        return "n=0".to_string();
    }
    format!(
        "n={} mean{:+.2} mad{:.2} [{:.2},{:.2}]ms",
        d.n,
        d.mean_err_ns() as f64 / 1e6,
        d.mad_ns() as f64 / 1e6,
        d.min_ns as f64 / 1e6,
        d.max_ns as f64 / 1e6,
    )
}

/// Everything on the heartbeat's lines that belongs to ONE window rather than to the session —
/// see [`VideoPump::close_window`].
struct WindowFigures {
    dropped: u64,
    holds: u64,
    held: Duration,
    min_slack_us: Option<i32>,
    cadence: CadenceTrace,
}

#[cfg(test)]
mod tests {
    use super::{Reopens, REOPENS, REOPEN_SPAN};
    use std::time::{Duration, Instant};

    #[test]
    fn reopening_stops_and_is_allowed_again_later() {
        let (mut reopens, start) = (Reopens(None), Instant::now());
        for n in 0..REOPENS {
            assert!(reopens.allow(start + Duration::from_secs(n.into())));
        }
        let last = start + Duration::from_secs((REOPENS - 1).into());
        assert!(!reopens.allow(last + Duration::from_secs(1)));
        assert!(reopens.allow(last + REOPEN_SPAN));
    }
}
