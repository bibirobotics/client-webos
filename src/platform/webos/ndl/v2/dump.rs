//! Bench-only dump of the video stream exactly as it is fed to NDL, for frame-pacing and tearing
//! checks on a PC. Off until asked, then started and stopped at will while a stream plays:
//!
//! - the pad chord Create/Back + L3 + R3 toggles it ([`toggle`], from the stream loop);
//! - a `dump_stream` file in the app directory starts one (its content: seconds, 1-120, default
//!   120) and is renamed `dump_stream.used`; a `dump_stop` file stops it and is deleted. A
//!   `dump_clear` file deletes every recording once none runs, and is deleted too. The files
//!   are looked for twice a second, so `ssh` to the TV is the remote control.
//!
//! Each recording writes `dump_<unix time>.h265` (the access units, back to back) and
//! `dump_<unix time>.csv` (one line per feed: arrival time, pts, size, NDL queue depth). It stops
//! on its own after its seconds, or when the dumps kept on the TV reach 400 MB in all: deleting
//! some makes room at once. The first frame of a launch deletes the dumps an earlier launch left.
//! Writing happens on its own thread through a bounded queue: the feed path only copies the unit,
//! and a full queue drops the copy (counted in the log), never the frame. Every start and stop
//! leaves a line for the stream's toast ([`take_notice`]).

use std::fs::File;
use std::io::{BufWriter, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Mutex, PoisonError};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const DIR: &str = "/media/developer/apps/usr/palm/applications/io.unom.punktfunk.client-webos";
const MAX_SECS: u64 = 120;
const MAX_BYTES: u64 = 400 * 1024 * 1024;
const POLL_NS: u64 = 500_000_000;
/// Ends the name of a recording about to be deleted.
const GONE: &str = ".gone";

struct Rec {
    t_ns: u64,
    pts_ns: u64,
    depth: i32,
    au: Vec<u8>,
}

struct Active {
    tx: SyncSender<Option<Rec>>,
    start_ns: u64,
    limit_ns: u64,
    bytes: u64,
    lost: u64,
}

struct State {
    cleared: bool,
    next_poll_ns: u64,
    /// Bytes the finished dumps still on the TV hold, counted when the running one started.
    total: u64,
    active: Option<Active>,
}

static STATE: Mutex<State> = Mutex::new(State {
    cleared: false,
    next_poll_ns: 0,
    total: 0,
    active: None,
});
static TOGGLE: AtomicBool = AtomicBool::new(false);
static NOTICE: Mutex<Option<String>> = Mutex::new(None);
static START: Mutex<Option<Instant>> = Mutex::new(None);

/// Monotonic ns since the first call in this process: the time base of the csv.
pub(super) fn now_ns() -> u64 {
    let mut start = START.lock().unwrap_or_else(PoisonError::into_inner);
    start.get_or_insert_with(Instant::now).elapsed().as_nanos() as u64
}

/// Starts a recording if none runs, else stops it: the pad chord's action.
pub fn toggle() {
    TOGGLE.store(true, Ordering::Relaxed);
}

/// The last start or stop, once, for the stream's toast.
pub fn take_notice() -> Option<String> {
    NOTICE.lock().unwrap_or_else(PoisonError::into_inner).take()
}

fn notice(text: String) {
    tracing::info!("stream dump: {text}");
    *NOTICE.lock().unwrap_or_else(PoisonError::into_inner) = Some(text);
}

/// The recordings on the TV: their `dump_*.h265` / `dump_*.csv` files.
fn recordings() -> Vec<std::fs::DirEntry> {
    let Ok(entries) = std::fs::read_dir(DIR) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with("dump_") && (name.ends_with(".h265") || name.ends_with(".csv"))
        })
        .collect()
}

/// Renamed here, deleted on a thread of their own: this runs on the video thread, and deleting
/// 400 MB held it for 0.3 s. Also takes what an earlier run was stopped before deleting.
fn delete_recordings() {
    for entry in recordings() {
        let path = entry.path();
        let mut gone = path.clone().into_os_string();
        gone.push(GONE);
        let _ = std::fs::rename(&path, gone);
    }
    let spawned = std::thread::Builder::new().name("dump-clear".into()).spawn(|| {
        for entry in std::fs::read_dir(DIR).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("dump_") && name.ends_with(GONE) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    });
    if let Err(e) = spawned {
        tracing::warn!("stream dump: could not delete the recordings: {e}");
    }
}

/// Bytes the recordings take.
fn stored() -> u64 {
    let sizes = recordings().into_iter().filter_map(|entry| entry.metadata().ok());
    sizes.map(|file| file.len()).sum()
}

fn open(secs: u64, now: u64, total: u64) -> Option<Active> {
    if total >= MAX_BYTES {
        notice("Enregistrement impossible : 400 Mo déjà enregistrés".into());
        return None;
    }
    let since_epoch = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let stamp = since_epoch.as_secs();
    let mut es = BufWriter::with_capacity(1 << 20, File::create(format!("{DIR}/dump_{stamp}.h265")).ok()?);
    let mut csv = BufWriter::new(File::create(format!("{DIR}/dump_{stamp}.csv")).ok()?);
    writeln!(csv, "n;t_ns;pts_ns;bytes;ndl_queue").ok()?;
    let (tx, rx) = sync_channel::<Option<Rec>>(512);
    std::thread::Builder::new()
        .name("stream-dump".into())
        .spawn(move || {
            let mut n: u64 = 0;
            while let Ok(Some(r)) = rx.recv() {
                let _ = es.write_all(&r.au);
                let _ = writeln!(csv, "{n};{};{};{};{}", r.t_ns, r.pts_ns, r.au.len(), r.depth);
                n += 1;
            }
            let _ = es.flush();
            let _ = csv.flush();
            tracing::info!(units = n, "stream dump closed");
        })
        .ok()?;
    tracing::info!(secs, stamp, "stream dump started");
    notice(format!("Enregistrement démarré ({secs} s max)"));
    Some(Active {
        tx,
        start_ns: now,
        limit_ns: now + secs * 1_000_000_000,
        bytes: 0,
        lost: 0,
    })
}

fn close(st: &mut State, why: &str) {
    if let Some(a) = st.active.take() {
        let _ = a.tx.send(None);
        let secs = now_ns().saturating_sub(a.start_ns) as f64 / 1e9;
        tracing::info!(lost = a.lost, bytes = a.bytes, why, "stream dump finished");
        let mo = a.bytes as f64 / 1_048_576.0;
        notice(format!("Enregistrement arrêté : {secs:.0} s, {mo:.0} Mo ({why})"));
    }
}

/// The two request files, twice a second: `Some(secs)` to start, `Some(0)` to stop.
fn poll_files() -> Option<u64> {
    let stop = format!("{DIR}/dump_stop");
    if std::fs::remove_file(&stop).is_ok() {
        return Some(0);
    }
    let trigger = format!("{DIR}/dump_stream");
    let text = std::fs::read_to_string(&trigger).ok()?;
    let _ = std::fs::rename(&trigger, format!("{DIR}/dump_stream.used"));
    let secs: u64 = text.trim().parse().unwrap_or(MAX_SECS);
    let secs = if secs == 0 { MAX_SECS } else { secs };
    Some(secs.min(MAX_SECS))
}

/// One fed unit. `t_ns` is [`now_ns`] taken before the feed (a full NDL queue blocks the feed).
pub(super) fn record(au: &[u8], pts_ns: u64, t_ns: u64, depth: impl FnOnce() -> Option<i32>) {
    let mut st = STATE.lock().unwrap_or_else(PoisonError::into_inner);
    if !st.cleared {
        st.cleared = true;
        delete_recordings();
    }
    let mut want: Option<u64> = None;
    if t_ns >= st.next_poll_ns {
        st.next_poll_ns = t_ns + POLL_NS;
        want = poll_files();
        // The running one's files are open: it is left for the next request.
        if st.active.is_none() && std::fs::remove_file(format!("{DIR}/dump_clear")).is_ok() {
            delete_recordings();
            notice("Enregistrements effacés".into());
        }
    }
    if TOGGLE.swap(false, Ordering::Relaxed) {
        want = Some(if st.active.is_some() { 0 } else { MAX_SECS });
    }
    match want {
        Some(0) => close(&mut st, "demandé"),
        Some(secs) if st.active.is_none() => {
            st.total = stored();
            st.active = open(secs, t_ns, st.total);
        }
        _ => {}
    }
    let total = st.total;
    let (late, full) = match st.active.as_ref() {
        Some(a) => (t_ns > a.limit_ns, total + a.bytes + au.len() as u64 > MAX_BYTES),
        None => return,
    };
    if late {
        close(&mut st, "durée atteinte");
        return;
    }
    if full {
        close(&mut st, "400 Mo atteints");
        return;
    }
    if let Some(a) = st.active.as_mut() {
        a.bytes += au.len() as u64;
        let rec = Rec {
            t_ns,
            pts_ns,
            depth: depth().unwrap_or(-1),
            au: au.to_vec(),
        };
        if let Err(TrySendError::Full(_)) = a.tx.try_send(Some(rec)) {
            a.lost += 1;
        }
    }
}
