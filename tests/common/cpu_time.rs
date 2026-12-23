//! The CPU time of the running thread, for tests that compare what two
//! evaluations cost: included with `#[path]`.

use std::time::{Duration, Instant};

/// The CPU time this thread has used: what the work done on it costs,
/// whatever else the machine runs. (Wall time also counts the time the
/// thread waits for a CPU, which on a busy machine hits a run of many time
/// slices far more than one that fits into a single slice: the ratio of the
/// two says nothing then.) The wall clock since a fixed start where no
/// per-thread clock is at hand.
pub fn thread_cpu_time() -> Duration {
    #[cfg(target_os = "linux")]
    {
        #[repr(C)]
        struct Timespec {
            tv_sec: std::ffi::c_long,
            tv_nsec: std::ffi::c_long,
        }
        extern "C" {
            fn clock_gettime(clock: i32, tp: *mut Timespec) -> i32;
        }
        const CLOCK_THREAD_CPUTIME_ID: i32 = 3;
        let mut ts = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `ts` is a valid, writable timespec.
        if unsafe { clock_gettime(CLOCK_THREAD_CPUTIME_ID, &mut ts) } == 0 {
            return Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32);
        }
    }
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed()
}
