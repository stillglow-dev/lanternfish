//! What each answer of a router took, seen from outside its handlers and
//! without a clock: whether the request's future had to wait for anything
//! (a timer, a permit, another task) before it was done.

use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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
}

/// The answers so far, in the order they were ready. Each is recorded
/// before it is sent, so a client that has its answer finds it here.
#[derive(Debug, Clone, Default)]
pub struct Answers(Arc<Mutex<Vec<Answer>>>);

impl Answers {
    /// `app`, with each of its answers recorded.
    pub fn watch(&self, app: axum::Router) -> axum::Router {
        let log = self.0.clone();
        app.layer(axum::middleware::from_fn(
            move |req: axum::extract::Request, next: axum::middleware::Next| {
                let log = log.clone();
                async move {
                    let path = req.uri().path().to_string();
                    let mut run = pin!(next.run(req));
                    let (mut waited, mut busy) = (false, Duration::ZERO);
                    let r = std::future::poll_fn(|cx| {
                        let t = Instant::now();
                        let p = run.as_mut().poll(cx);
                        busy += t.elapsed();
                        waited |= p.is_pending();
                        p
                    })
                    .await;
                    log.lock().unwrap().push(Answer {
                        path,
                        status: r.status().as_u16(),
                        waited,
                        busy,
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

/// `answers` were given at once: none waited for anything, and none of the
/// middle ones blocked its thread. For the second there is no event to
/// see, so it is measured against `others`, answers of the same router on
/// the same machine: the median is under all of theirs together.
pub fn assert_at_once(answers: &[Answer], others: &[Answer]) {
    assert!(!answers.is_empty() && others.len() >= 20);
    let waited: Vec<&Answer> = answers.iter().filter(|a| a.waited).collect();
    assert!(waited.is_empty(), "waited before answering: {waited:?}");
    let mut busy: Vec<Duration> = answers.iter().map(|a| a.busy).collect();
    busy.sort();
    let median = busy[busy.len() / 2];
    let all: Duration = others.iter().map(|a| a.busy).sum();
    assert!(
        median < all,
        "blocked its thread: median {median:?}, {} others together {all:?}",
        others.len()
    );
}
