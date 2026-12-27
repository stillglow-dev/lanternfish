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

/// The steps that the database took for `st`, after its rows were read. Does
/// nothing outside of tests.
#[inline(always)]
pub(crate) fn step_sql(st: &rusqlite::Statement<'_>) {
    #[cfg(test)]
    step(usize::try_from(st.get_status(rusqlite::StatementStatus::VmStep)).unwrap_or(0));
    #[cfg(not(test))]
    let _ = st;
}

/// The steps that `f` takes on this thread.
#[cfg(test)]
pub(crate) fn steps_of(f: impl FnOnce()) -> u64 {
    STEPS.with(|s| s.set(0));
    f();
    STEPS.with(std::cell::Cell::get)
}

/// The work that is left for one snapshot. It is counted in steps and not
/// measured in time, so the same input always gives the same answer.
#[derive(Debug)]
pub(crate) struct Budget(std::cell::Cell<usize>);

impl Budget {
    pub(crate) fn new(steps: usize) -> Self {
        Budget(std::cell::Cell::new(steps))
    }

    /// Whether there is some left after `n` more steps.
    pub(crate) fn spend(&self, n: usize) -> bool {
        step(n);
        self.0.set(self.0.get().saturating_sub(n));
        self.0.get() > 0
    }

    /// [`spend`](Self::spend) for a text of `n` bytes.
    pub(crate) fn spend_text(&self, n: usize) -> bool {
        self.spend(1 + n / 32)
    }
}
