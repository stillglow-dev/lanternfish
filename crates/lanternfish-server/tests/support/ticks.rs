//! Time as the machine gives it out, for upper bounds in tests.
//!
//! A test that says "answered within two seconds" by the wall clock fails
//! at random on a busy machine; one that allows a minute no longer sees a
//! product that sleeps for five seconds. [`Ticks`] counts short sleeps of
//! a thread of the test itself: while the machine runs nothing, or hardly
//! anything, of this process, the count hardly moves either. A product
//! that waits is seen in full, because the thread goes on counting.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

pub const TICK: Duration = Duration::from_millis(20);

pub struct Ticks {
    n: Arc<AtomicU32>,
    done: Arc<AtomicBool>,
}

impl Ticks {
    pub fn start() -> Ticks {
        let t = Ticks {
            n: Arc::new(AtomicU32::new(0)),
            done: Arc::new(AtomicBool::new(false)),
        };
        let (n, done) = (t.n.clone(), t.done.clone());
        std::thread::spawn(move || {
            while !done.load(Ordering::SeqCst) {
                std::thread::sleep(TICK);
                n.fetch_add(1, Ordering::SeqCst);
            }
        });
        t
    }

    /// The ticks counted since the start, as a duration: never more than
    /// the wall clock's, and less on a machine that did not keep up.
    pub fn elapsed(&self) -> Duration {
        TICK * self.n.load(Ordering::SeqCst)
    }
}

impl Drop for Ticks {
    fn drop(&mut self) {
        self.done.store(true, Ordering::SeqCst);
    }
}
