//! Time as the machine gives it out, for upper bounds in tests.
//!
//! A test that says "answered within two seconds" by the wall clock fails
//! at random on a busy machine; one that allows a minute no longer sees a
//! product that sleeps for five seconds. [`Ticks`] counts short sleeps of
//! a thread of the test itself, each at the time it really took, so the
//! count does not fall behind the clock on a machine that keeps up. A sleep
//! that took far longer than it should counts only [`MOST`]: the machine
//! did not run this process meanwhile. A product that waits is seen in
//! full, because the thread goes on counting.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const TICK: Duration = Duration::from_millis(20);

/// The most that one tick counts. A thread that sleeps for [`TICK`] on a
/// machine that has a processor for it is back well before this.
const MOST: Duration = Duration::from_millis(30);

/// What the ticks came to, and when the last one was counted.
#[derive(Debug, Clone, Copy)]
struct Count {
    sum: Duration,
    last: Instant,
}

impl Count {
    /// The count at `now`, with the tick that is still running.
    fn at(self, now: Instant) -> Duration {
        self.sum + now.saturating_duration_since(self.last).min(MOST)
    }
}

pub struct Ticks {
    count: Arc<Mutex<Count>>,
    done: Arc<AtomicBool>,
}

impl Ticks {
    pub fn start() -> Ticks {
        let t = Ticks {
            count: Arc::new(Mutex::new(Count {
                sum: Duration::ZERO,
                last: Instant::now(),
            })),
            done: Arc::new(AtomicBool::new(false)),
        };
        let (count, done) = (t.count.clone(), t.done.clone());
        std::thread::spawn(move || {
            while !done.load(Ordering::SeqCst) {
                std::thread::sleep(TICK);
                let mut c = count.lock().unwrap();
                let now = Instant::now();
                *c = Count {
                    sum: c.at(now),
                    last: now,
                };
            }
        });
        t
    }

    /// The time counted since the start: never more than the wall clock's,
    /// the same on a machine that keeps up, and less on one that did not.
    pub fn elapsed(&self) -> Duration {
        let c = self.count.lock().unwrap();
        c.at(Instant::now())
    }
}

impl Drop for Ticks {
    fn drop(&mut self) {
        self.done.store(true, Ordering::SeqCst);
    }
}
