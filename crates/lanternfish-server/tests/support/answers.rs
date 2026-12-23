//! What each answer of a router took, seen from outside its handlers and
//! without a clock: whether the request's future had to wait for anything
//! (a timer, a permit, another task) before it was done.

use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::ticks::{TICK, Ticks};

/// The most ticks one answer may take inside its polls. An answer costs
/// some milliseconds, so ten ticks are far above it; and they are under the
/// shortest time that a test here allows an answer by the clock (0.3 s), so
/// that no block past such a limit goes unseen. The ticks stand still while
/// the machine does not run this process.
const MOST_BLOCKED: Duration = Duration::from_millis(200);

#[derive(Debug, Clone)]
pub struct Answer {
    pub path: String,
    pub status: u16,
    /// The future was not done the first time it was polled.
    pub waited: bool,
    /// The time spent inside the polls. A handler that blocks its thread
    /// does not show in `waited`, but here; compare it only with that of
    /// other answers of the same test.
    pub busy: Duration,
    /// The same time in [`Ticks`], which can be judged for one answer alone.
    pub blocked: Duration,
}

/// The answers so far, in the order they were ready. Each is recorded
/// before it is sent, so a client that has its answer finds it here.
#[derive(Debug, Clone, Default)]
pub struct Answers(Arc<Mutex<Vec<Answer>>>);

impl Answers {
    /// `app`, with each of its answers recorded.
    pub fn watch(&self, app: axum::Router) -> axum::Router {
        let log = self.0.clone();
        let ticks = Arc::new(Ticks::start());
        app.layer(axum::middleware::from_fn(
            move |req: axum::extract::Request, next: axum::middleware::Next| {
                let (log, ticks) = (log.clone(), ticks.clone());
                async move {
                    let path = req.uri().path().to_string();
                    let mut run = pin!(next.run(req));
                    let (mut waited, mut busy) = (false, Duration::ZERO);
                    let mut blocked = Duration::ZERO;
                    let r = std::future::poll_fn(|cx| {
                        let (t, before) = (Instant::now(), ticks.elapsed());
                        let p = run.as_mut().poll(cx);
                        busy += t.elapsed();
                        blocked += ticks.elapsed() - before;
                        waited |= p.is_pending();
                        p
                    })
                    .await;
                    log.lock().unwrap().push(Answer {
                        path,
                        status: r.status().as_u16(),
                        waited,
                        busy,
                        blocked,
                    });
                    r
                }
            },
        ))
    }

    /// The answers to `path` with `status` since the last call; the rest
    /// of what was recorded until now is dropped.
    pub fn take(&self, path: &str, status: u16) -> Vec<Answer> {
        let all = std::mem::take(&mut *self.0.lock().unwrap());
        all.into_iter()
            .filter(|a| a.path == path && a.status == status)
            .collect()
    }
}

/// None of `answers` waited for anything, and none blocked its thread (or
/// worked on it) for [`MOST_BLOCKED`]. A task that an answer leaves behind,
/// and that blocks the runtime then, does not show here: for that, time the
/// next request.
pub fn assert_none_blocked(answers: &[Answer]) {
    assert!(!answers.is_empty());
    let waited: Vec<&Answer> = answers.iter().filter(|a| a.waited).collect();
    assert!(waited.is_empty(), "waited before answering: {waited:?}");
    let blocked: Vec<&Answer> = answers
        .iter()
        .filter(|a| a.blocked >= MOST_BLOCKED)
        .collect();
    assert!(blocked.is_empty(), "blocked their thread: {blocked:?}");
}

/// `answers` were given at once: [`assert_none_blocked`], and, for shorter
/// blocks of them all, the median is measured against `others`, answers of
/// the same router on the same machine: it is under all of theirs together,
/// or under one tick, which is what an answer costs that has to wait for a
/// processor once.
pub fn assert_at_once(answers: &[Answer], others: &[Answer]) {
    assert_none_blocked(answers);
    assert!(others.len() >= 20);
    let mut busy: Vec<Duration> = answers.iter().map(|a| a.busy).collect();
    busy.sort();
    let median = busy[busy.len() / 2];
    let all: Duration = others.iter().map(|a| a.busy).sum();
    assert!(
        median < all.max(TICK),
        "blocked its thread: median {median:?}, {} others together {all:?}",
        others.len()
    );
}
