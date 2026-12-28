//! Raises the streaming threads above the TV's own services.
//!
//! The four cores also run the TV's audio server, its picture control and a few dozen app
//! threads. At the default priority the video thread of a C1 was runnable but waiting for a core
//! about a fifth of the time, now and then for 20 ms: a picture went out late and the panel
//! repeated the one before it. At 60 fps that was 4.6 % of the feeds off by half a refresh or
//! more, and 0.3 % with these threads raised.
//!
//! The app's `RLIMIT_NICE` allows it. The threads of the core, of NDL and of its decode pipeline are found by
//! name, since the app does not start them, and some start or restart during a session: hence a
//! sweep now and then rather than one call.

use std::sync::atomic::{AtomicU32, Ordering};

/// Just under the TV's audio server at -11, and well under SDL's audio thread at -20.
const NICE: i32 = -10;
/// The kernel's lowest.
const LOWEST: i32 = 19;

/// The names' starts, as `comm` has them (15 bytes): the app's own threads with the video pump, the
/// transport, the demuxer, the vsync reader, and NDL's feed and decode threads.
const NAMES: [&str; 5] = ["punktfunk", "tokio-rt-worker", "vsync-lock", "video-src", "lxvideodec"];

fn wanted(comm: &str) -> bool {
    NAMES.iter().any(|name| comm.starts_with(name))
}

/// Puts the calling thread behind all the others. For work the picture must not wait for: a thread
/// starts at the priority of the one that spawned it, which may be a raised one.
pub fn lower_this_thread() {
    set_this_thread(LOWEST);
}

/// Puts the calling thread at the default priority: behind the picture, level with the TV's
/// services. For live work that is not the picture, which would else keep its spawner's.
pub fn default_this_thread() {
    set_this_thread(0);
}

fn set_this_thread(nice: i32) {
    // SAFETY: no pointers; 0 is the calling thread.
    if unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, nice) } != 0 {
        tracing::warn!("thread priority: {}", std::io::Error::last_os_error());
    }
}

/// Raises every streaming thread running now. Logs when their number changes.
pub fn raise_stream_threads() {
    static RAISED: AtomicU32 = AtomicU32::new(u32::MAX);

    let Ok(tasks) = std::fs::read_dir("/proc/self/task") else {
        return;
    };
    let mut raised = 0;
    let mut refused = None;
    for task in tasks.flatten() {
        let Some(tid) = task.file_name().to_str().and_then(|name| name.parse::<u32>().ok()) else {
            continue;
        };
        // A thread may end between the listing and the read.
        let Ok(comm) = std::fs::read_to_string(task.path().join("comm")) else {
            continue;
        };
        if !wanted(comm.trim()) {
            continue;
        }
        // SAFETY: no pointers; a thread that has ended is refused.
        if unsafe { libc::setpriority(libc::PRIO_PROCESS, tid, NICE) } == 0 {
            raised += 1;
        } else {
            refused = Some(std::io::Error::last_os_error());
        }
    }
    if RAISED.swap(raised, Ordering::Relaxed) != raised {
        match refused {
            Some(e) => tracing::warn!("stream threads: {raised} raised to nice {NICE}, the last refusal: {e}"),
            None => tracing::info!("stream threads: {raised} raised to nice {NICE}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_streaming_threads() {
        for comm in [
            "punktfunk-webos",
            "punktfunk-demux",
            "tokio-rt-worker",
            "lxvideodec0:src",
        ] {
            assert!(wanted(comm), "{comm}");
        }
        for comm in ["SDLAudioP15", "HIDAPI Rumble", "pad-mic", "mali-mem-purge"] {
            assert!(!wanted(comm), "{comm}");
        }
    }
}
