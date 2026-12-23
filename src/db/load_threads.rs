//! The threads that load the independent parts of a database side by side.
//!
//! Opening a database reads files that do not depend on each other and can be
//! decoded at the same time on several cores ([`LoadThreads::run`]). But a
//! server opens databases while it answers queries on others, and may open
//! several at once: the cores are shared by all opens of the process, so there
//! is one limit for the process ([`MAX_LOADING`]) and not one for each open.
//!
//! The limit is a limit on *additional* threads: the thread that opens a
//! database counts, but never waits. An open that finds the limit reached (or
//! runs on a machine with one core) loads its parts one after the other on its
//! own thread. The result is the same either way.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};

/// How many threads of the process load at the same time, the opening ones
/// included; fewer on a machine with fewer cores.
const MAX_LOADING: usize = 4;

/// One part of a load: leaves its result where its maker finds it.
pub(crate) type Part<'a> = Box<dyn FnOnce() + Send + 'a>;

/// The threads that are loading, and how many there may be.
pub(crate) struct LoadThreads {
    loading: AtomicUsize,
    /// Looked up when it is first needed: finding the number of cores reads
    /// several files.
    limit: OnceLock<usize>,
    /// Threads started so far, for tests.
    #[cfg(test)]
    pub(crate) started: AtomicUsize,
}

impl LoadThreads {
    const fn unlimited_yet() -> LoadThreads {
        LoadThreads {
            loading: AtomicUsize::new(0),
            limit: OnceLock::new(),
            #[cfg(test)]
            started: AtomicUsize::new(0),
        }
    }

    /// The one limit of this process.
    pub(crate) fn of_process() -> &'static LoadThreads {
        static SHARED: LoadThreads = LoadThreads::unlimited_yet();
        &SHARED
    }

    /// A limit of its own: `limit` threads, the calling ones included.
    #[cfg(test)]
    pub(crate) fn new(limit: usize) -> LoadThreads {
        LoadThreads {
            limit: OnceLock::from(limit),
            ..LoadThreads::unlimited_yet()
        }
    }

    /// Run `parts`, each once: the first one on the calling thread, the others
    /// on whichever thread is free next, the calling one or those the limit
    /// leaves. Put the longest first: the calling thread's allocations are the
    /// cheapest (glibc extends the heap of any other thread page by page).
    /// Returns when all have ended; a panic in one is passed on.
    pub(crate) fn run(&self, parts: Vec<Part<'_>>) {
        self.loading.fetch_add(1, Ordering::Relaxed);
        let _caller = Loading(self);
        let others = parts.len().saturating_sub(1);
        let queue = Mutex::new(parts.into_iter());
        let next = || queue.lock().unwrap_or_else(PoisonError::into_inner).next();
        let first = next();
        let work = || {
            while let Some(part) = next() {
                part();
            }
        };
        std::thread::scope(|scope| {
            let mut started = Vec::new();
            for _ in 0..others {
                let Some(another) = self.begin_another() else {
                    break;
                };
                let thread = std::thread::Builder::new()
                    .name("gstore-load".into())
                    // As much as the server's threads, which open databases too.
                    .stack_size(crate::server::WORKER_STACK_SIZE)
                    .spawn_scoped(scope, || {
                        let _another = another;
                        work();
                    });
                // What a thread that cannot be started would have done is
                // left in the queue.
                let Ok(thread) = thread else { break };
                #[cfg(test)]
                self.started.fetch_add(1, Ordering::Relaxed);
                started.push(thread);
            }
            if let Some(first) = first {
                first();
            }
            work();
            for thread in started {
                if let Err(panic) = thread.join() {
                    std::panic::resume_unwind(panic);
                }
            }
        });
    }

    /// Count one more thread as loading, unless the limit is reached.
    fn begin_another(&self) -> Option<Loading<'_>> {
        let limit = *self.limit.get_or_init(|| {
            let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
            cores.min(MAX_LOADING)
        });
        let mut now = self.loading.load(Ordering::Relaxed);
        while now < limit {
            let (one_more, relaxed) = (now + 1, Ordering::Relaxed);
            match self
                .loading
                .compare_exchange_weak(now, one_more, relaxed, relaxed)
            {
                Ok(_) => return Some(Loading(self)),
                Err(other) => now = other,
            }
        }
        None
    }
}

/// A thread that is loading, until dropped.
struct Loading<'a>(&'a LoadThreads);

impl Drop for Loading<'_> {
    fn drop(&mut self) {
        self.0.loading.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    fn count(counter: &AtomicUsize) -> usize {
        counter.load(Ordering::Relaxed)
    }

    fn on_load_thread() -> bool {
        std::thread::current().name() == Some("gstore-load")
    }

    #[test]
    fn parts_run_at_the_same_time_the_first_on_the_calling_thread() {
        let threads = LoadThreads::new(4);
        let all = Barrier::new(4);
        let ran_on: Vec<OnceLock<bool>> = (0..4).map(|_| OnceLock::new()).collect();
        let parts = ran_on.iter().map(|slot| -> Part {
            Box::new(|| {
                // Passed only when the other parts are running too.
                all.wait();
                slot.set(on_load_thread()).unwrap();
            })
        });
        threads.run(parts.collect());
        let ran_on: Vec<bool> = ran_on.iter().map(|slot| *slot.get().unwrap()).collect();
        assert_eq!(ran_on, [false, true, true, true]);
        assert_eq!((count(&threads.started), count(&threads.loading)), (3, 0));
    }

    #[test]
    fn without_a_place_left_the_parts_run_in_order_on_the_calling_thread() {
        let run = |threads: &LoadThreads| {
            let order = Mutex::new(Vec::new());
            let parts = (0..4).map(|n| -> Part {
                let order = &order;
                Box::new(move || order.lock().unwrap().push((n, on_load_thread())))
            });
            threads.run(parts.collect());
            let in_order: Vec<_> = (0..4).map(|n| (n, false)).collect();
            assert_eq!(order.into_inner().unwrap(), in_order);
            assert_eq!(count(&threads.started), 0);
        };
        // One core; and three opens under way that take all places.
        run(&LoadThreads::new(1));
        let threads = LoadThreads::new(3);
        threads.loading.store(3, Ordering::Relaxed);
        run(&threads);
        assert_eq!(count(&threads.loading), 3);
        LoadThreads::new(4).run(Vec::new());
    }

    #[test]
    fn one_limit_holds_for_all_opens_together() {
        let threads = LoadThreads::new(3);
        let (running, most, ran) = (
            AtomicUsize::new(0),
            AtomicUsize::new(0),
            AtomicUsize::new(0),
        );
        let part = || -> Part {
            Box::new(|| {
                if on_load_thread() {
                    let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                    most.fetch_max(now, Ordering::SeqCst);
                    std::thread::yield_now();
                    running.fetch_sub(1, Ordering::SeqCst);
                }
                ran.fetch_add(1, Ordering::SeqCst);
            })
        };
        std::thread::scope(|scope| {
            for _ in 0..6 {
                scope.spawn(|| {
                    for _ in 0..200 {
                        threads.run((0..4).map(|_| part()).collect());
                    }
                });
            }
        });
        // The opening thread counts, so there are at most two more.
        assert!(count(&most) <= 2, "{}", count(&most));
        assert_eq!(count(&ran), 6 * 200 * 4);
        assert_eq!(count(&threads.loading), 0);
    }

    #[test]
    fn a_panic_reaches_the_caller_after_the_other_parts_have_ended() {
        for (limit, bad) in [(1, 0), (1, 1), (2, 0), (2, 1)] {
            let threads = LoadThreads::new(limit);
            let ended = AtomicUsize::new(0);
            let both = Barrier::new(limit);
            let parts = (0..2).map(|n| -> Part {
                let (ended, both) = (&ended, &both);
                Box::new(move || {
                    both.wait();
                    assert!(n != bad, "part {n}");
                    ended.fetch_add(1, Ordering::SeqCst);
                })
            });
            let run = std::panic::AssertUnwindSafe(|| threads.run(parts.collect()));
            let panic = std::panic::catch_unwind(run).unwrap_err();
            let text = panic.downcast_ref::<String>().cloned().unwrap_or_default();
            assert_eq!(text, format!("part {bad}"));
            // On one thread, what comes after the panic does not run.
            assert_eq!(count(&ended), usize::from((limit, bad) != (1, 0)));
            assert_eq!(count(&threads.loading), 0);
        }
    }
}
