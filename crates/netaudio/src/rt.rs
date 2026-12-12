//! Real-time scheduling for network threads (Linux). A packet that waits for a busy CPU
//! arrives late at the audio thread, so the threads feeding it should preempt ordinary
//! work, just below the audio threads themselves.
//!
//! The thread asks for `SCHED_FIFO` directly, which works when `RLIMIT_RTPRIO` allows it
//! (e.g. a member of the `pipewire` group on Ubuntu). Otherwise it asks RealtimeKit over
//! D-Bus, the way PipeWire gets real-time scheduling for its own audio threads.

use std::process::Command;

/// How the calling thread got real-time scheduling, and at which priority.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Realtime {
    /// `SCHED_FIFO` set by the thread itself.
    Direct(u8),
    /// `SCHED_RR` granted by RealtimeKit.
    RtKit(u8),
}

const RTKIT: [&str; 4] = [
    "--system",
    "org.freedesktop.RealtimeKit1",
    "/org/freedesktop/RealtimeKit1",
    "org.freedesktop.RealtimeKit1",
];

/// Gives the calling thread real-time priority `priority` (1-99). Through RealtimeKit the
/// priority is capped one below its maximum, which PipeWire's audio threads get. Call it
/// at the start of a thread, never from an audio callback (it may start `busctl`).
/// The error says why neither way worked.
pub fn promote_current_thread(priority: u8) -> Result<Realtime, String> {
    let priority = priority.clamp(1, 99);
    let param = libc::sched_param {
        sched_priority: priority as i32,
    };
    // SAFETY: plain syscall wrappers on the calling thread.
    let r = unsafe { libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_FIFO, &param) };
    if r == 0 {
        return Ok(Realtime::Direct(priority));
    }
    let direct = std::io::Error::from_raw_os_error(r);
    match via_rtkit(priority) {
        Ok(p) => Ok(Realtime::RtKit(p)),
        Err(e) => Err(format!("SCHED_FIFO: {direct}; rtkit: {e}")),
    }
}

fn via_rtkit(priority: u8) -> Result<u8, String> {
    let max = rtkit_property("MaxRealtimePriority")?;
    let rttime = rtkit_property("RTTimeUSecMax")?;
    let priority = (priority as i64).min(max - 1).max(1) as u8;
    // RealtimeKit only serves processes that limit how long a real-time thread may run
    // without blocking. Ours block on sockets all the time.
    let mut lim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: plain syscall wrappers with valid pointers.
    unsafe {
        libc::getrlimit(libc::RLIMIT_RTTIME, &mut lim);
        if lim.rlim_max > rttime as u64 {
            let want = libc::rlimit {
                rlim_cur: rttime as u64,
                rlim_max: rttime as u64,
            };
            if libc::setrlimit(libc::RLIMIT_RTTIME, &want) != 0 {
                return Err("cannot set RLIMIT_RTTIME".into());
            }
        }
    }
    // SAFETY: gettid has no preconditions.
    let tid = unsafe { libc::gettid() };
    let out = Command::new("busctl")
        .args(&RTKIT[..1])
        .arg("call")
        .args(&RTKIT[1..])
        .args(["MakeThreadRealtimeWithPID", "ttu"])
        .arg(std::process::id().to_string())
        .arg(tid.to_string())
        .arg(priority.to_string())
        .output()
        .map_err(|e| format!("busctl: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    // RealtimeKit sets SCHED_RR | SCHED_RESET_ON_FORK.
    // SAFETY: plain syscall wrapper on the calling thread.
    let policy = unsafe { libc::sched_getscheduler(0) } & !libc::SCHED_RESET_ON_FORK;
    if policy == libc::SCHED_RR || policy == libc::SCHED_FIFO {
        Ok(priority)
    } else {
        Err("rtkit answered, but the thread is not real-time".into())
    }
}

/// An integer property of RealtimeKit (`busctl` prints e.g. `i 20`).
fn rtkit_property(name: &str) -> Result<i64, String> {
    let out = Command::new("busctl")
        .args(&RTKIT[..1])
        .arg("get-property")
        .args(&RTKIT[1..])
        .arg(name)
        .output()
        .map_err(|e| format!("busctl: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .nth(1)
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| format!("unreadable {name}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether this machine allows it or not, the call must answer and, on success, the
    /// thread must really be real-time.
    #[test]
    fn promotes_or_explains() {
        std::thread::spawn(|| match promote_current_thread(10) {
            Ok(rt) => {
                // SAFETY: plain syscall wrapper on the calling thread.
                let policy = unsafe { libc::sched_getscheduler(0) } & !libc::SCHED_RESET_ON_FORK;
                assert!(
                    policy == libc::SCHED_FIFO || policy == libc::SCHED_RR,
                    "{rt:?}"
                );
            }
            Err(e) => assert!(!e.is_empty()),
        })
        .join()
        .unwrap();
    }
}
