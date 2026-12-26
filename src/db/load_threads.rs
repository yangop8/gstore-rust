//! The threads that load the independent parts of a database side by side.
//!
//! Opening a database reads files, or parts of one file, that do not depend on
//! each other and can be decoded at the same time on several cores
//! ([`LoadThreads::run`]). But a server opens databases while it answers queries
//! on others, and may open several at once: the cores are shared by all opens of
//! the process, so there is one limit for the process ([`MAX_LOADING`]) and not
//! one for each open.
//!
//! The limit is a limit on *additional* threads: a thread that opens a
//! database and has parts to share out counts, but never waits. An open that
//! finds the limit reached (or runs on a machine with one core) loads its parts
//! one after the other on its own thread. The result is the same either way.
//! An open without such parts (a small database, another layout) starts no
//! thread and is not counted ([`LoadThreads::run_if_long`]).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};

/// How many threads of the process load at the same time, the opening ones
/// included; fewer on a machine with fewer cores.
const MAX_LOADING: usize = 4;

/// One part of a load: about how long it takes, in any unit the parts of a load
/// share (the bytes to decode), and what to do, which leaves its result where
/// its maker finds it.
pub(crate) type Part<'a> = (u64, Box<dyn FnOnce() + Send + 'a>);

/// How many threads are worth starting beside the calling one, which takes the
/// longest of `parts`: as many as it takes that each has at most a third more to
/// do than that. One more would hardly end the load earlier, and it costs
/// memory: what a thread allocated stays with the process when the database is
/// closed, in an area of glibc's that another thread of the next open may not
/// get.
fn helpers(parts: &[Part<'_>]) -> usize {
    let total: u64 = parts.iter().map(|&(size, _)| size).sum();
    let longest = parts.iter().map(|&(size, _)| size).max().unwrap_or(0);
    (3 * (total - longest)).div_ceil(4 * longest.max(1)) as usize
}

/// Whether parts of these sizes are worth a thread: whether all but the longest
/// are at least `from` long together. What takes a moment only is not: a new
/// thread waits for a core where all are busy.
pub(crate) fn worth_sharing(sizes: &[u64], from: u64) -> bool {
    let longest = sizes.iter().max().unwrap_or(&0);
    sizes.iter().sum::<u64>() - longest >= from
}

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

    /// Run `parts`, each once: side by side ([`run`](Self::run)) if they are
    /// [worth sharing](worth_sharing), else one after the other on the calling
    /// thread, in their order.
    pub(crate) fn run_if_long(&self, parts: Vec<Part<'_>>, side_by_side_from: u64) {
        let sizes: Vec<u64> = parts.iter().map(|&(size, _)| size).collect();
        if worth_sharing(&sizes, side_by_side_from) {
            self.run(parts);
        } else {
            for (_, part) in parts {
                part();
            }
        }
    }

    /// Run `parts`, each once: the longest one on the calling thread, the others,
    /// longest first, on whichever thread is free next, the calling one or those
    /// the limit leaves of the ones worth starting. (The calling thread's
    /// allocations are the cheapest: glibc extends the heap of any other
    /// thread page by page.) Returns when all have ended; a panic in one is
    /// passed on.
    pub(crate) fn run(&self, mut parts: Vec<Part<'_>>) {
        self.loading.fetch_add(1, Ordering::Relaxed);
        let _caller = Loading(self);
        let helpers = helpers(&parts);
        parts.sort_by_key(|&(size, _)| std::cmp::Reverse(size));
        let queue = Mutex::new(parts.into_iter());
        let next = || queue.lock().unwrap_or_else(PoisonError::into_inner).next();
        let first = next();
        let work = || {
            while let Some((_, part)) = next() {
                part();
            }
        };
        std::thread::scope(|scope| {
            let mut started = Vec::new();
            for _ in 0..helpers {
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
            if let Some((_, longest)) = first {
                longest();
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
    fn parts_run_at_the_same_time_the_longest_on_the_calling_thread() {
        let threads = LoadThreads::new(4);
        let all = Barrier::new(4);
        let ran_on: Vec<OnceLock<bool>> = (0..4).map(|_| OnceLock::new()).collect();
        let sizes = [97, 98, 99, 98];
        let parts = ran_on.iter().zip(sizes).map(|(slot, size)| -> Part {
            let run = || {
                // Passed only when the other parts are running too.
                all.wait();
                slot.set(on_load_thread()).unwrap();
            };
            (size, Box::new(run))
        });
        let parts: Vec<Part> = parts.collect();
        // With fewer threads the parts would wait for each other for ever.
        assert_eq!(helpers(&parts), 3);
        threads.run(parts);
        let ran_on: Vec<bool> = ran_on.iter().map(|slot| *slot.get().unwrap()).collect();
        assert_eq!(ran_on, [true, true, false, true]);
        assert_eq!((count(&threads.started), count(&threads.loading)), (3, 0));
    }

    #[test]
    fn only_threads_worth_starting_are_started() {
        let started = |sizes: &[u64]| {
            let threads = LoadThreads::new(9);
            let ran = AtomicUsize::new(0);
            let run = || {
                ran.fetch_add(1, Ordering::Relaxed);
            };
            let parts = sizes.iter().map(|&size| -> Part { (size, Box::new(run)) });
            threads.run(parts.collect());
            assert_eq!(count(&ran), sizes.len());
            count(&threads.started)
        };
        assert_eq!(started(&[]), 0);
        assert_eq!(started(&[5]), 0);
        assert_eq!(started(&[0, 0]), 0);
        assert_eq!(started(&[5, 5]), 1);
        // One thread takes both of the shorter parts, and an empty one.
        assert_eq!(started(&[90, 60, 60, 0]), 1);
        assert_eq!(started(&[0, 60, 61, 90]), 2);
        assert_eq!(started(&[9, 9, 9, 1]), 2);
        assert_eq!(started(&[9, 9, 9, 9]), 3);
    }

    #[test]
    fn short_parts_run_in_order_on_the_calling_thread() {
        let run = |sizes: [u64; 3], from: u64| {
            let threads = LoadThreads::new(4);
            let order = Mutex::new(Vec::new());
            let parts = sizes.iter().enumerate().map(|(n, &size)| -> Part {
                let (order, threads) = (&order, &threads);
                let run = move || {
                    order.lock().unwrap().push((n, on_load_thread()));
                    // Only an open that shares its parts out is counted.
                    assert_eq!(count(&threads.loading) > 0, sizes == [4, 50, 6]);
                };
                (size, Box::new(run))
            });
            threads.run_if_long(parts.collect(), from);
            assert_eq!(count(&threads.loading), 0);
            (order.into_inner().unwrap(), count(&threads.started))
        };
        let in_order: Vec<_> = (0..3).map(|n| (n, false)).collect();
        // The longest part does not count: it stays on the calling thread.
        for sizes in [[3, 50, 6], [50, 0, 9], [0, 9, 9], [0, 0, 0]] {
            assert_eq!(run(sizes, 10), (in_order.clone(), 0), "{sizes:?}");
        }
        let (mut order, started) = run([4, 50, 6], 10);
        order.sort_unstable();
        assert_eq!(order.iter().map(|&(n, _)| n).collect::<Vec<_>>(), [0, 1, 2]);
        assert_eq!((order[1].1, started), (false, 1));
        LoadThreads::new(4).run_if_long(Vec::new(), 1);
    }

    #[test]
    fn without_a_place_left_the_parts_run_in_order_on_the_calling_thread() {
        let run = |threads: &LoadThreads| {
            let order = Mutex::new(Vec::new());
            let parts = (0..4).map(|n| -> Part {
                let order = &order;
                let run = move || order.lock().unwrap().push((n, on_load_thread()));
                (9 - n, Box::new(run))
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
        let part = || {
            if on_load_thread() {
                let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                most.fetch_max(now, Ordering::SeqCst);
                std::thread::yield_now();
                running.fetch_sub(1, Ordering::SeqCst);
            }
            ran.fetch_add(1, Ordering::SeqCst);
        };
        std::thread::scope(|scope| {
            for _ in 0..6 {
                scope.spawn(|| {
                    for _ in 0..200 {
                        threads.run((0..4).map(|_| -> Part { (1, Box::new(part)) }).collect());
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
                let run = move || {
                    both.wait();
                    assert!(n != bad, "part {n}");
                    ended.fetch_add(1, Ordering::SeqCst);
                };
                (9 - n, Box::new(run))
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
