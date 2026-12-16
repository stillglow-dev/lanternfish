//! One host's sync loop: scheduler → reconciler → outbox dispatcher.
//!
//! Synchronous on purpose for now: git runs as blocking subprocesses and
//! the plain-git adapter needs no runtime. The daemon (tokio, receiver)
//! wraps [`SyncLoop::tick`] in `spawn_blocking` when it lands.

use crate::cost::Budget;
use crate::model::{ChangeCause, RefChange, RepoKey, UnixMillis};
use crate::reconcile::{Outcome, ReconcileError, Reconciler};
use crate::schedule::Scheduler;
use crate::store::{Sinks, Store};

/// What one tick did.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct TickReport {
    pub reconciled: Vec<(RepoKey, ChangeCause)>,
    pub changes: Vec<RefChange>,
    pub deferred: Vec<RepoKey>,
    pub failed: Vec<(RepoKey, String)>,
    pub skipped: Vec<RepoKey>,
    pub quarantined: Vec<RepoKey>,
    /// Committed with an advertisement over a cap (R49): new refs wait.
    pub ref_capped: Vec<RepoKey>,
    pub delivered: usize,
    /// Fetches refused by git's object checks (TM-G8): repo and msg-id.
    /// Also listed in `failed`.
    pub object_checks: Vec<(RepoKey, String)>,
    /// Outbox rows left undelivered in place as written by a newer release
    /// (R55), reported on every tick while they are pending; the caller
    /// logs each label once.
    pub held_outbox: Vec<crate::store::HeldRows>,
}

/// A host's loop state.
#[derive(Debug)]
pub struct SyncLoop<'a> {
    pub reconciler: Reconciler<'a>,
    pub scheduler: Scheduler,
    pub budget: Budget,
}

impl SyncLoop<'_> {
    /// Track every repo of the host that the store knows, resuming any
    /// persisted schedule.
    pub fn load(&mut self, store: &Store, now: UnixMillis) -> anyhow::Result<()> {
        self.scheduler
            .load(store.schedule_rows_for_host(self.reconciler.host.id())?);
        for r in store.repos_for_host(self.reconciler.host.id())? {
            self.scheduler.add_repo(&r.key, now);
        }
        Ok(())
    }

    /// Reconcile one repo now and record the schedule outcome.
    pub fn run_one(
        &mut self,
        store: &mut Store,
        key: &RepoKey,
        cause: ChangeCause,
        tier: crate::cost::Tier,
        now: UnixMillis,
        report: &mut TickReport,
    ) -> anyhow::Result<()> {
        let sched = &mut self.scheduler;
        let mut planned = None;
        let res =
            self.reconciler
                .reconcile(store, &mut self.budget, key, cause, tier, now, &mut |f| {
                    let row = sched.plan_success_at(key, cause, f.changes, f.now, f.confirmed_at);
                    planned.clone_from(&row);
                    row
                });
        match res {
            Ok(Outcome::Committed {
                changes, over_cap, ..
            }) => {
                if let Some(row) = planned {
                    sched.commit(row, cause, now);
                }
                if over_cap {
                    report.ref_capped.push(key.clone());
                }
                report.reconciled.push((key.clone(), cause));
                report.changes.extend(changes);
            }
            Ok(Outcome::Deferred { denied }) => {
                if let Some(row) = sched.plan_deferred(key, denied.retry_at, now) {
                    store.put_schedule(&row)?;
                    sched.commit(row, ChangeCause::Poll, now);
                }
                report.deferred.push(key.clone());
            }
            Ok(o @ (Outcome::Quarantined { .. } | Outcome::Skipped { .. })) => {
                // Park the repo at the ceiling so it never sits at the head
                // of the due queue (it would crowd out live repos). A skip
                // keeps its interval (the overdue deadline reads it).
                let row = if matches!(o, Outcome::Skipped { .. }) {
                    sched.plan_parked(key, now)
                } else {
                    sched.plan_idle(key, now)
                };
                if let Some(row) = row {
                    store.put_schedule(&row)?;
                    sched.commit(row, ChangeCause::Poll, now);
                }
                if matches!(o, Outcome::Quarantined { .. }) {
                    report.quarantined.push(key.clone());
                } else {
                    report.skipped.push(key.clone());
                }
            }
            Err(e @ ReconcileError::WrongHost { .. }) => {
                // Not this loop's repo: never plan (that would overwrite the
                // owning host's persisted row); stop tracking it.
                sched.forget(key);
                report.failed.push((key.clone(), e.to_string()));
            }
            Err(e) => {
                let msg = match &e {
                    ReconcileError::Host(h) => h.to_string(),
                    other => other.to_string(),
                };
                if let Some(row) = sched.plan_failure(key, &msg, now) {
                    store.put_schedule(&row)?;
                    sched.commit(row, ChangeCause::Poll, now);
                }
                if matches!(e, ReconcileError::Store(_)) {
                    return Err(e.into());
                }
                if let ReconcileError::Host(crate::error::HostError::ObjectCheck {
                    msg_id, ..
                }) = &e
                {
                    report.object_checks.push((key.clone(), msg_id.clone()));
                }
                report.failed.push((key.clone(), msg));
            }
        }
        Ok(())
    }

    /// Apply the throttle signals the adapter recorded (REST 429s and
    /// delayed 200s) to the budget.
    pub fn apply_throttle(&mut self, now: UnixMillis) {
        let default = self.reconciler.cfg.throttle_default;
        for (bucket, d) in self.reconciler.host.drain_throttle() {
            self.budget
                .throttle(&bucket, d.unwrap_or(default), now.0 as f64 / 1000.0);
        }
    }

    /// Run every due reconcile (at most `max`), then drain the outbox.
    pub fn tick(
        &mut self,
        store: &mut Store,
        sinks: &Sinks<'_>,
        now: UnixMillis,
        max: usize,
    ) -> anyhow::Result<TickReport> {
        self.tick_with(store, sinks, now, max, &mut |_, _| Ok(()))
    }

    /// [`SyncLoop::tick`], calling `after` with the store and the budget
    /// after each reconcile (R112 review M1: the daemon saves the budget
    /// there, so a crash inside a tick forgets at most one reconcile's
    /// calls past its save cadence).
    pub fn tick_with(
        &mut self,
        store: &mut Store,
        sinks: &Sinks<'_>,
        now: UnixMillis,
        max: usize,
        after: &mut dyn FnMut(&mut Store, &mut Budget) -> anyhow::Result<()>,
    ) -> anyhow::Result<TickReport> {
        let mut report = TickReport::default();
        self.apply_throttle(now);
        for due in self.scheduler.due_bounded(now, max) {
            self.run_one(store, &due.repo, due.cause, due.tier, now, &mut report)?;
            self.apply_throttle(now);
            after(store, &mut self.budget)?;
        }
        let d = store.dispatch_pass(sinks, 512, now)?;
        report.delivered += d.acked;
        report.held_outbox = d.held;
        Ok(report)
    }
}
