//! Bench-only dump of the video stream exactly as it is fed to NDL, for frame-pacing and tearing
//! checks on a PC. Off unless the app directory holds a `dump_stream` file whose content is a
//! number of seconds (1-120): the next session then writes `dump_<unix time>.h265` (the access
//! units, back to back) and `dump_<unix time>.csv` (one line per feed: arrival time, pts, size,
//! NDL queue depth) next to it, and renames the trigger to `dump_stream.used` so it runs once.
//! Every launch first deletes the dumps an earlier session left, and a dump stops at 400 MB.
//! Writing happens on its own thread through a bounded queue: the feed path only copies the unit,
//! and a full queue drops the copy (counted in the log), never the frame.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const DIR: &str = "/media/developer/apps/usr/palm/applications/io.unom.punktfunk.client-webos";
const MAX_SECS: u64 = 120;
const MAX_BYTES: u64 = 400 * 1024 * 1024;

struct Rec {
    t_ns: u64,
    pts_ns: u64,
    depth: i32,
    au: Vec<u8>,
}

struct Dump {
    tx: SyncSender<Option<Rec>>,
    limit_ns: u64,
    bytes: u64,
    lost: u64,
    done: bool,
}

static DUMP: OnceLock<Mutex<Option<Dump>>> = OnceLock::new();
static START: OnceLock<Instant> = OnceLock::new();

/// Monotonic ns since the first call in this process: the time base of the csv.
pub(super) fn now_ns() -> u64 {
    START.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

/// Deletes the `dump_*.h265` / `dump_*.csv` files an earlier session left.
fn clear_old() {
    if let Ok(entries) = std::fs::read_dir(DIR) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("dump_") && (name.ends_with(".h265") || name.ends_with(".csv")) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

fn open() -> Option<Dump> {
    clear_old();
    let trigger = format!("{DIR}/dump_stream");
    let secs: u64 = std::fs::read_to_string(&trigger).ok()?.trim().parse().ok()?;
    if secs == 0 {
        return None;
    }
    let secs = secs.min(MAX_SECS);
    let _ = std::fs::rename(&trigger, format!("{DIR}/dump_stream.used"));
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
    let start = now_ns();
    Some(Dump {
        tx,
        limit_ns: start + secs * 1_000_000_000,
        bytes: 0,
        lost: 0,
        done: false,
    })
}

/// One fed unit. `t_ns` is [`now_ns`] taken before the feed (a full NDL queue blocks the feed).
pub(super) fn record(au: &[u8], pts_ns: u64, t_ns: u64, depth: impl FnOnce() -> Option<i32>) {
    let cell = DUMP.get_or_init(|| Mutex::new(open()));
    let mut guard = cell.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(d) = guard.as_mut() else { return };
    if d.done {
        return;
    }
    if t_ns > d.limit_ns || d.bytes + au.len() as u64 > MAX_BYTES {
        d.done = true;
        let _ = d.tx.send(None);
        tracing::info!(lost = d.lost, bytes = d.bytes, "stream dump finished");
        return;
    }
    d.bytes += au.len() as u64;
    let rec = Rec {
        t_ns,
        pts_ns,
        depth: depth().unwrap_or(-1),
        au: au.to_vec(),
    };
    if let Err(TrySendError::Full(_)) = d.tx.try_send(Some(rec)) {
        d.lost += 1;
    }
}
