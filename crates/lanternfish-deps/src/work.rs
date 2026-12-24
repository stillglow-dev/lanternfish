//! Counts the steps of loops over repository content, for the tests that say
//! how the work grows with the input. Repository content is untrusted: a
//! small file must not cause work that grows with the square of its size.

#[cfg(test)]
thread_local! {
    static STEPS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// `n` more steps. Does nothing outside of tests.
#[inline(always)]
pub(crate) fn step(n: usize) {
    #[cfg(test)]
    STEPS.with(|s| s.set(s.get().saturating_add(n as u64)));
    #[cfg(not(test))]
    let _ = n;
}

/// The steps that `f` takes on this thread.
#[cfg(test)]
pub(crate) fn steps_of(f: impl FnOnce()) -> u64 {
    STEPS.with(|s| s.set(0));
    f();
    STEPS.with(std::cell::Cell::get)
}
