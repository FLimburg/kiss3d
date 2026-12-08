//! Pool of reusable staging buffers for pipelined GPU readback.
//!
//! A readback needs one buffer on the GPU side while a consumer may still read the previous
//! one, possibly on another thread. Consumers hand buffers back through [`StagingPool::return_handle`],
//! so a buffer is never in two places at once and no frame allocates a new one.

use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Duration;

/// What [`StagingPool::take`] found.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Taken<T> {
    /// An idle buffer that fits.
    Reuse(T),
    /// None is available: the caller creates a buffer and hands it back later.
    CreateNew,
}

pub(crate) struct StagingPool<T> {
    idle: Vec<T>,
    returned: Receiver<T>,
    return_to: Sender<T>,
    /// Buffers that exist: idle, in flight, or held by a consumer.
    total: usize,
    max: usize,
}

impl<T> StagingPool<T> {
    /// A pool that creates at most `max` buffers while all of them are in use.
    pub(crate) fn new(max: usize) -> Self {
        let (return_to, returned) = channel();
        Self {
            idle: Vec::new(),
            returned,
            return_to,
            total: 0,
            max,
        }
    }

    /// For a consumer that gives its buffer back from another thread.
    pub(crate) fn return_handle(&self) -> Sender<T> {
        self.return_to.clone()
    }

    /// Gives back a buffer that was taken from this pool.
    pub(crate) fn give(&mut self, item: T) {
        self.accept(item);
    }

    /// An idle buffer for which `fits` holds. When every buffer is in use and the pool is
    /// at its maximum, waits up to `wait` for one to come back. After that it asks for a
    /// new one anyway instead of stalling the render loop for good, the excess buffer is
    /// dropped once it is handed back.
    pub(crate) fn take(&mut self, fits: impl Fn(&T) -> bool, wait: Duration) -> Taken<T> {
        self.drain_returned();
        loop {
            if let Some(pos) = self.idle.iter().position(&fits) {
                return Taken::Reuse(self.idle.swap_remove(pos));
            }

            // The idle buffers are too small (for example after a resize), drop them.
            self.total -= self.idle.len();
            self.idle.clear();

            if self.total < self.max {
                self.total += 1;
                return Taken::CreateNew;
            }

            match self.recv_wait(wait) {
                Some(item) => self.accept(item),
                None => {
                    self.total += 1;
                    return Taken::CreateNew;
                }
            }
        }
    }

    /// Keeps a returned buffer, or drops it when the pool grew past its maximum.
    fn accept(&mut self, item: T) {
        if self.total > self.max {
            self.total -= 1;
        } else {
            self.idle.push(item);
        }
    }

    fn drain_returned(&mut self) {
        while let Ok(item) = self.returned.try_recv() {
            self.accept(item);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn recv_wait(&self, wait: Duration) -> Option<T> {
        self.returned.recv_timeout(wait).ok()
    }

    // There is nothing to wait for without threads
    #[cfg(target_arch = "wasm32")]
    fn recv_wait(&self, _wait: Duration) -> Option<T> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use std::time::Instant;

    const SHORT: Duration = Duration::from_millis(10);

    fn any(_: &u32) -> bool {
        true
    }

    #[test]
    fn creates_buffers_up_to_the_maximum() {
        let mut pool = StagingPool::<u32>::new(2);

        assert_eq!(pool.take(any, SHORT), Taken::CreateNew);
        assert_eq!(pool.take(any, SHORT), Taken::CreateNew);
        assert_eq!(pool.total, 2);
    }

    #[test]
    fn reuses_a_buffer_that_was_given_back() {
        let mut pool = StagingPool::<u32>::new(2);
        assert_eq!(pool.take(any, SHORT), Taken::CreateNew);

        pool.give(7);

        assert_eq!(pool.take(any, SHORT), Taken::Reuse(7));
        assert_eq!(pool.total, 1);
    }

    #[test]
    fn reuses_a_buffer_returned_from_another_thread() {
        let mut pool = StagingPool::<u32>::new(1);
        assert_eq!(pool.take(any, SHORT), Taken::CreateNew);

        let handle = pool.return_handle();
        handle.send(3).unwrap();

        assert_eq!(pool.take(any, SHORT), Taken::Reuse(3));
    }

    #[test]
    fn waits_for_a_buffer_when_all_are_in_use() {
        let mut pool = StagingPool::<u32>::new(1);
        assert_eq!(pool.take(any, SHORT), Taken::CreateNew);

        let handle = pool.return_handle();
        let giver = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            handle.send(9).unwrap();
        });

        let start = Instant::now();
        assert_eq!(pool.take(any, Duration::from_secs(5)), Taken::Reuse(9));
        assert!(start.elapsed() >= Duration::from_millis(40));
        giver.join().unwrap();
    }

    #[test]
    fn asks_for_a_new_buffer_after_the_wait_and_drops_the_excess_later() {
        let mut pool = StagingPool::<u32>::new(1);
        assert_eq!(pool.take(any, SHORT), Taken::CreateNew);

        // Nothing comes back in time: a second buffer is allowed.
        assert_eq!(pool.take(any, SHORT), Taken::CreateNew);
        assert_eq!(pool.total, 2);

        // The first one to come back is dropped, the next one is kept.
        pool.give(1);
        assert_eq!(pool.total, 1);
        assert!(pool.idle.is_empty());
        pool.give(2);
        assert_eq!(pool.idle, vec![2]);
    }

    #[test]
    fn drops_idle_buffers_that_are_too_small() {
        let mut pool = StagingPool::<u32>::new(2);
        assert_eq!(pool.take(|_| true, SHORT), Taken::CreateNew);
        pool.give(5);

        // A bigger frame needs at least 10.
        assert_eq!(pool.take(|size| *size >= 10, SHORT), Taken::CreateNew);

        assert!(pool.idle.is_empty());
        assert_eq!(pool.total, 1);
    }

    #[test]
    fn picks_a_fitting_buffer_among_idle_ones() {
        let mut pool = StagingPool::<u32>::new(3);
        for _ in 0..2 {
            assert_eq!(pool.take(any, SHORT), Taken::CreateNew);
        }
        pool.give(5);
        pool.give(20);

        assert_eq!(pool.take(|size| *size >= 10, SHORT), Taken::Reuse(20));
    }
}
