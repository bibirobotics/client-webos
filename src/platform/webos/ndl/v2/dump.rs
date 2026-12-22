//! Bench-only dump of the video stream exactly as it is fed to NDL, for frame-pacing and tearing
//! checks on a PC. Off until asked, then started and stopped at will while a stream plays:
//!
//! - the pad chord Create/Back + L3 + R3 toggles it ([`toggle`], from the stream loop);
//! - a `dump_stream` file in the app directory starts one (its content: seconds, 1-120, default
//!   120) and is renamed `dump_stream.used`; a `dump_stop` file stops it and is deleted. A
//!   `dump_clear` file deletes every recording once none runs, and is deleted too. The files
//!   are looked for four times a second, so `ssh` to the TV is the remote control.
//!
//! Each recording writes `dump_<unix time>.h265` (the access units, back to back) and
//! `dump_<unix time>.csv` (one line per feed: arrival time, pts, size, NDL queue depth). It stops
//! on its own after its seconds, or when the dumps kept on the TV reach 400 MB in all: deleting
//! some makes room at once. The first frame of a launch deletes the dumps an earlier launch left.
//! The feed path only copies the unit into a bounded queue, and a full queue drops the copy
//! (counted in the log), never the frame: every file is touched on threads of the dump's own, one
//! that waits for requests ([`watch`]) and one that writes. That one pushes each MB out to the
//! flash as it goes ([`Steady`]): left to pile up in memory, they went out all at once and froze
//! the picture for up to a second. Both run at the lowest priority. Every start and stop leaves a
//! line for the stream's toast ([`take_notice`]).

use std::fs::File;
use std::io::{BufWriter, Write};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::platform::webos::priority::lower_this_thread;

const DIR: &str = "/media/developer/apps/usr/palm/applications/io.unom.punktfunk.client-webos";
const MAX_SECS: u64 = 120;
const MAX_BYTES: u64 = 400 * 1024 * 1024;
const POLL: Duration = Duration::from_millis(250);
/// Units the writer may be behind by, in bytes: a second and more of the highest bitrate, where
/// the flash was seen to hold one write for 0.6 s.
const MAX_QUEUED: usize = 48 * 1024 * 1024;
/// Ends the name of a recording about to be deleted.
const GONE: &str = ".gone";

struct Rec {
    t_ns: u64,
    pts_ns: u64,
    depth: i32,
    au: Vec<u8>,
}

struct Active {
    tx: SyncSender<Rec>,
    /// Bytes sent and not yet written.
    queued: Arc<AtomicUsize>,
    start_ns: u64,
    limit_ns: u64,
    bytes: u64,
    lost: u64,
}

struct State {
    watching: bool,
    /// Bytes the finished dumps still on the TV hold, counted when the running one started.
    total: u64,
    active: Option<Active>,
}

static STATE: Mutex<State> = Mutex::new(State {
    watching: false,
    total: 0,
    active: None,
});
static TOGGLE: AtomicBool = AtomicBool::new(false);
static NOTICE: Mutex<Option<String>> = Mutex::new(None);
static START: Mutex<Option<Instant>> = Mutex::new(None);

/// Held for moments only, never across a file: the video thread takes it on every unit.
fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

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

/// Renamed first, so that none counts as a recording while they go one by one. Also takes what an
/// earlier run was stopped before deleting.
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

/// A file whose every write waits until it is on the flash, then leaves the page cache.
struct Steady {
    file: File,
    written: i64,
}

impl Write for Steady {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.file.write(buf)?;
        let fd = self.file.as_raw_fd();
        let flags = libc::SYNC_FILE_RANGE_WAIT_BEFORE | libc::SYNC_FILE_RANGE_WRITE | libc::SYNC_FILE_RANGE_WAIT_AFTER;
        // SAFETY: plain syscalls on a descriptor `self.file` keeps open. Both only pace the write:
        // refused, the data still goes out the usual way.
        unsafe {
            libc::sync_file_range(fd, self.written, n as i64, flags);
            libc::posix_fadvise64(fd, 0, 0, libc::POSIX_FADV_DONTNEED);
        }
        self.written += n as i64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

/// Bytes the recordings take.
fn stored() -> u64 {
    let sizes = recordings().into_iter().filter_map(|entry| entry.metadata().ok());
    sizes.map(|file| file.len()).sum()
}

fn open(secs: u64, total: u64) -> Option<Active> {
    if total >= MAX_BYTES {
        notice("Enregistrement impossible : 400 Mo déjà enregistrés".into());
        return None;
    }
    let since_epoch = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let stamp = since_epoch.as_secs();
    let file = File::create(format!("{DIR}/dump_{stamp}.h265")).ok()?;
    let mut es = BufWriter::with_capacity(1 << 20, Steady { file, written: 0 });
    let mut csv = BufWriter::new(File::create(format!("{DIR}/dump_{stamp}.csv")).ok()?);
    writeln!(csv, "n;t_ns;pts_ns;bytes;ndl_queue").ok()?;
    let (tx, rx) = sync_channel::<Rec>(512);
    let queued = Arc::new(AtomicUsize::new(0));
    let left = Arc::clone(&queued);
    std::thread::Builder::new()
        .name("stream-dump".into())
        .spawn(move || {
            lower_this_thread();
            let mut n: u64 = 0;
            // Until the sender is dropped, which leaves what is queued to be written first.
            while let Ok(r) = rx.recv() {
                let line = writeln!(csv, "{n};{};{};{};{}", r.t_ns, r.pts_ns, r.au.len(), r.depth);
                if let Err(e) = es.write_all(&r.au).and(line) {
                    tracing::warn!("stream dump: write failed: {e}");
                    break;
                }
                left.fetch_sub(r.au.len(), Ordering::Relaxed);
                n += 1;
            }
            let _ = es.flush();
            let _ = csv.flush();
            tracing::info!(units = n, "stream dump closed");
        })
        .ok()?;
    tracing::info!(secs, stamp, "stream dump started");
    notice(format!("Enregistrement démarré ({secs} s max)"));
    let now = now_ns();
    Some(Active {
        tx,
        queued,
        start_ns: now,
        limit_ns: now + secs * 1_000_000_000,
        bytes: 0,
        lost: 0,
    })
}

fn close(st: &mut State, why: &str) {
    if let Some(a) = st.active.take() {
        let secs = now_ns().saturating_sub(a.start_ns) as f64 / 1e9;
        tracing::info!(lost = a.lost, bytes = a.bytes, why, "stream dump finished");
        let mo = a.bytes as f64 / 1_048_576.0;
        notice(format!("Enregistrement arrêté : {secs:.0} s, {mo:.0} Mo ({why})"));
    }
}

/// The two request files: `Some(secs)` to start, `Some(0)` to stop.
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

/// Answers the requests, for as long as the app runs.
fn watch() {
    lower_this_thread();
    delete_recordings();
    loop {
        let running = state().active.is_some();
        let mut want = poll_files();
        // The running one's files are open: it is left for the next request.
        if !running && std::fs::remove_file(format!("{DIR}/dump_clear")).is_ok() {
            delete_recordings();
            notice("Enregistrements effacés".into());
        }
        if TOGGLE.swap(false, Ordering::Relaxed) {
            want = Some(if running { 0 } else { MAX_SECS });
        }
        match want {
            Some(0) => close(&mut state(), "demandé"),
            Some(secs) if !running => {
                let total = stored();
                let active = open(secs, total);
                let mut st = state();
                st.total = total;
                st.active = active;
            }
            _ => {}
        }
        std::thread::sleep(POLL);
    }
}

/// One fed unit. `t_ns` is [`now_ns`] taken before the feed (a full NDL queue blocks the feed).
pub(super) fn record(au: &[u8], pts_ns: u64, t_ns: u64, depth: impl FnOnce() -> Option<i32>) {
    let mut st = state();
    if !st.watching {
        st.watching = true;
        if let Err(e) = std::thread::Builder::new().name("dump-watch".into()).spawn(watch) {
            tracing::warn!("stream dump: no thread for the requests: {e}");
        }
    }
    let total = st.total;
    let Some(a) = st.active.as_mut() else {
        return;
    };
    if t_ns > a.limit_ns {
        close(&mut st, "durée atteinte");
        return;
    }
    if total + a.bytes + au.len() as u64 > MAX_BYTES {
        close(&mut st, "400 Mo atteints");
        return;
    }
    if a.queued.load(Ordering::Relaxed) + au.len() > MAX_QUEUED {
        a.lost += 1;
        return;
    }
    let rec = Rec {
        t_ns,
        pts_ns,
        depth: depth().unwrap_or(-1),
        au: au.to_vec(),
    };
    a.queued.fetch_add(au.len(), Ordering::Relaxed);
    match a.tx.try_send(rec) {
        Ok(()) => a.bytes += au.len() as u64,
        Err(TrySendError::Full(_)) => {
            a.queued.fetch_sub(au.len(), Ordering::Relaxed);
            a.lost += 1;
        }
        Err(TrySendError::Disconnected(_)) => close(&mut st, "écriture impossible"),
    }
}
