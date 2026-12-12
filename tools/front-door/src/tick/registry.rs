//! Registry contract for independently budgeted scheduled tasks.
//!
//! Every task carries its own wall budget. The runner samples one clock for a
//! whole pass, caps each worker at its own deadline, and holds a single-flight
//! lease until the worker actually returns, including past an overrun.

use super::TaskResult;
use provenant_core::{Clock, Deadline, DurationMicros, WallTime};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

/// The sampled time and budget one task worker may spend.
#[derive(Clone, Copy)]
pub(super) struct TaskContext {
    pub wall: WallTime,
    pub deadline: Deadline,
}

/// A tick task owns its worker execution and returns the same durable result
/// shape used by the existing scheduler.
pub(super) trait TickTask: Send + Sync {
    fn name(&self) -> &'static str;
    fn enabled(&self) -> bool {
        true
    }
    fn budget(&self) -> DurationMicros;
    fn run(&self, ctx: TaskContext) -> TaskResult;
}

/// A named task whose body is a scoped closure. The lifetime stays scoped so a
/// task can borrow resolved roots and config without leaking them into state.
pub(super) struct TaskDef {
    name: &'static str,
    enabled: bool,
    budget: DurationMicros,
    body: Box<dyn Fn(TaskContext) -> TaskResult + Send + Sync + 'static>,
}

impl TaskDef {
    pub(super) fn new(
        name: &'static str,
        enabled: bool,
        budget: DurationMicros,
        body: impl Fn(TaskContext) -> TaskResult + Send + Sync + 'static,
    ) -> Self {
        Self {
            name,
            enabled,
            budget,
            body: Box::new(body),
        }
    }
}

impl TickTask for TaskDef {
    fn name(&self) -> &'static str {
        self.name
    }
    fn enabled(&self) -> bool {
        self.enabled
    }
    fn budget(&self) -> DurationMicros {
        self.budget
    }
    fn run(&self, ctx: TaskContext) -> TaskResult {
        (self.body)(ctx)
    }
}

/// What one visit cost: wall time on the task clock and CPU time on the
/// worker thread. Waiting for a slot or a lease is not part of a task's cost.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Cost {
    pub wall_micros: u64,
    pub cpu_micros: u64,
}

/// One task's durable outcome, paired with its name for the report.
pub(super) struct TaskOutcome {
    pub name: &'static str,
    pub result: TaskResult,
    pub cost: Cost,
}

/// Host-wide task locks remain held by the actual worker until it exits.
#[derive(Clone)]
pub(super) struct TaskLeases {
    root: PathBuf,
    tick_lock: Option<Arc<provenant_os::fs::LockGuard>>,
}

impl TaskLeases {
    pub(super) fn new(root: PathBuf) -> Self {
        Self {
            root,
            tick_lock: None,
        }
    }

    pub(super) fn with_tick_lock(mut self, lock: Arc<provenant_os::fs::LockGuard>) -> Self {
        self.tick_lock = Some(lock);
        self
    }

    fn try_hold(&self, name: &'static str) -> Result<provenant_os::fs::LockGuard, String> {
        let directory = provenant_config::private_directory(&self.root.join("tick"), true)
            .map_err(|error| error.to_string())?;
        directory
            .try_lock(
                format!("{name}.lock").as_ref(),
                provenant_os::fs::LockMode::Exclusive,
            )
            .map_err(|error| error.to_string())
    }
}

/// A fairness cursor. Keys are `project/subject`; a `Busy` or `OverBudget`
/// visit is retried first on the next pass, and every visit moves `last`
/// forward so a pass never loops on one subject forever.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Cursor {
    #[serde(default)]
    retry: Vec<String>,
    #[serde(default)]
    last: Option<String>,
    /// Subjects that advanced nothing on their last visits, so a pass can move
    /// on to the others.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    resting: std::collections::BTreeMap<String, Rest>,
}

/// One subject's wait: it ends when the time comes or its record changes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Rest {
    until: WallTime,
    /// A stamp of the subject's record when the wait began.
    seen: String,
}

/// How long a subject that advanced nothing is left alone, and the shorter wait after a
/// failure that may clear with no change to its record (a missing worktree restored).
pub(crate) const REST_SECONDS: u64 = 300;
pub(crate) const TRANSIENT_REST_SECONDS: u64 = 120;

fn rest_until(now: WallTime, seconds: u64) -> Option<WallTime> {
    DurationMicros::from_seconds(seconds)
        .ok()
        .and_then(|rest| now.checked_add(rest).ok())
}

/// What a visit to a subject came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Visit {
    /// It made progress, however long that took.
    Advanced,
    /// It had nothing to do.
    Nothing,
    /// Another holder had it or the budget ran out first: try it first next pass.
    Busy,
    /// It can do nothing until its record changes.
    Stuck,
    /// It can do nothing until its record changes or this time comes, whichever
    /// is first; the subject rest still caps the wait.
    StuckUntil(WallTime),
    /// A failure that may clear without any change to the record.
    Transient,
}

impl Cursor {
    /// Retry-front first, then the remaining due subjects in due order.
    pub(crate) fn order(&self, due: &[String]) -> Vec<String> {
        let mut ordered: Vec<String> = self
            .retry
            .iter()
            .filter(|key| due.contains(*key))
            .cloned()
            .collect();
        let start = self
            .last
            .as_ref()
            .and_then(|last| due.iter().position(|key| key == last))
            .map_or(0, |index| (index + 1) % due.len());
        for key in due.iter().cycle().skip(start).take(due.len()) {
            if !ordered.contains(key) {
                ordered.push(key.clone());
            }
        }
        ordered
    }

    /// Whether `key` is still resting after a visit that advanced nothing. A change
    /// to its record (`seen`) ends the rest, so new work is never held back, and a
    /// rest set by a clock that has since moved back is ignored.
    pub(crate) fn is_resting(&self, key: &str, now: WallTime, seen: &str) -> bool {
        let limit = DurationMicros::from_seconds(REST_SECONDS)
            .ok()
            .and_then(|rest| now.checked_add(rest).ok());
        self.resting.get(key).is_some_and(|rest| {
            now < rest.until && limit.is_some_and(|limit| rest.until <= limit) && rest.seen == seen
        })
    }

    /// Pass over a subject that is resting, so the pass spends its budget on the rest.
    pub(crate) fn skip_if_resting(&mut self, key: &str, now: WallTime, seen: &str) -> bool {
        let resting = self.is_resting(key, now, seen);
        if resting {
            self.advance(key, false);
        }
        resting
    }

    /// Close a visit. `seen` is the record's stamp taken before the visit, so a change
    /// made during it ends the rest at once. Only a visit that advanced nothing rests: one
    /// that made progress and overran its budget is retried first, as is one that was Busy.
    pub(crate) fn finish(
        &mut self,
        key: &str,
        now: WallTime,
        seen: String,
        visit: Visit,
        overran: bool,
    ) {
        let (rest, retry) = match (visit, overran) {
            (Visit::Advanced, overran) => (None, overran),
            (Visit::StuckUntil(until), true) => {
                // An overrun still never rests past the subject's next timer.
                let cap = rest_until(now, REST_SECONDS);
                (Some(cap.map_or(until, |cap| until.min(cap))), false)
            }
            (_, true) => (rest_until(now, REST_SECONDS), false),
            (Visit::Busy, false) => (None, true),
            (Visit::Nothing, false) => (None, false),
            (Visit::Stuck, false) => (rest_until(now, REST_SECONDS), false),
            (Visit::StuckUntil(until), false) => {
                let cap = rest_until(now, REST_SECONDS);
                (Some(cap.map_or(until, |cap| until.min(cap))), false)
            }
            (Visit::Transient, false) => (rest_until(now, TRANSIENT_REST_SECONDS), false),
        };
        if visit == Visit::Advanced {
            self.resting.remove(key);
        }
        if let Some(until) = rest {
            self.resting.insert(key.to_owned(), Rest { until, seen });
        }
        self.advance(key, retry);
    }

    /// Drop waits for subjects that are no longer pending, so the file stays small.
    pub(crate) fn forget_but(&mut self, due: &[String]) {
        self.resting.retain(|key, _| due.contains(key));
    }

    /// Advance past a visited subject. Only `Busy` and `OverBudget` leave a
    /// retry marker; every other outcome is released.
    pub(crate) fn advance(&mut self, key: &str, retry: bool) {
        self.retry.retain(|entry| entry.as_str() != key);
        if retry {
            self.retry.push(key.to_owned());
        }
        self.last = Some(key.to_owned());
    }
}

fn reserve_slot(active: &AtomicUsize, slots: usize) -> bool {
    let mut current = active.load(Ordering::SeqCst);
    while current < slots {
        match active.compare_exchange_weak(current, current + 1, Ordering::SeqCst, Ordering::SeqCst)
        {
            Ok(_) => return true,
            Err(observed) => current = observed,
        }
    }
    false
}

/// Run enabled tasks concurrently under `concurrency`, each under its own
/// deadline. Results come back in declaration order regardless of completion
/// order, so `tick --json` stays stable.
pub(super) fn run_tasks<V: TickTask + 'static>(
    tasks: Vec<V>,
    concurrency: usize,
    leases: &TaskLeases,
    clock: &(impl Clock + Clone + Send + 'static),
    wall: WallTime,
    holder: &str,
) -> Result<Vec<TaskOutcome>, String> {
    let count = tasks.len();
    let queue = Arc::new(Mutex::new(tasks.into_iter().enumerate()));
    let outcomes = Arc::new(Mutex::new(Vec::with_capacity(count)));
    let lock_failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let slots = concurrency.max(1).min(count.max(1));
    let active = Arc::new(AtomicUsize::new(0));
    std::thread::scope(|scope| {
        for _ in 0..slots {
            let queue = Arc::clone(&queue);
            let outcomes = Arc::clone(&outcomes);
            let active = Arc::clone(&active);
            let lock_failed = Arc::clone(&lock_failed);
            scope.spawn(move || {
                loop {
                    let Ok(mut queue) = queue.lock() else {
                        lock_failed.store(true, Ordering::SeqCst);
                        break;
                    };
                    let next = queue.next();
                    drop(queue);
                    let Some((index, task)) = next else {
                        break;
                    };
                    let name = task.name();
                    let (result, cost) = if !task.enabled() {
                        (TaskResult::disabled(wall), Cost::default())
                    } else {
                        let now = clock.mono_now();
                        let deadline = Deadline::after(now, task.budget())
                            .unwrap_or_else(|_| Deadline::at(now));
                        match leases.try_hold(name) {
                            Err(error) => (
                                TaskResult::busy(wall, &format!("{holder}: {error}")),
                                Cost::default(),
                            ),
                            Ok(guard) if !reserve_slot(&active, slots) => {
                                drop(guard);
                                (
                                    TaskResult::busy(
                                        wall,
                                        "tick concurrency occupied by overrunning workers",
                                    ),
                                    Cost::default(),
                                )
                            }
                            Ok(guard) => {
                                let worker_active = Arc::clone(&active);
                                let (send, receive) = mpsc::sync_channel(1);
                                // A task may read and advance graphs, so its worker takes
                                // the shared graph stack, not the default thread stack.
                                let slot_active = Arc::clone(&worker_active);
                                // The worker may outlive this call (an overrunning task), so it
                                // owns a clone of the clock instead of borrowing it.
                                let worker_clock = clock.clone();
                                let tick_lock = leases.tick_lock.clone();
                                let spawned = std::thread::Builder::new()
                                    .stack_size(provenant_fabric_runtime::graph::GRAPH_STACK_BYTES)
                                    .spawn(move || {
                                        let _guard = guard;
                                        let _tick_lock = tick_lock;
                                        let started = worker_clock.mono_now();
                                        let cpu_started =
                                            provenant_os::sys::resources::thread_cpu_micros();
                                        let result =
                                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                                                || task.run(TaskContext { wall, deadline }),
                                            ));
                                        let cost = Cost {
                                            wall_micros: worker_clock
                                                .mono_now()
                                                .as_micros()
                                                .saturating_sub(started.as_micros()),
                                            cpu_micros:
                                                provenant_os::sys::resources::thread_cpu_micros()
                                                    .saturating_sub(cpu_started),
                                        };
                                        worker_active.fetch_sub(1, Ordering::SeqCst);
                                        if let Ok(result) = result {
                                            let _ = send.send((result, cost));
                                        }
                                    });
                                if let Err(error) = spawned {
                                    slot_active.fetch_sub(1, Ordering::SeqCst);
                                    (
                                        TaskResult::busy(
                                            wall,
                                            &format!("worker failed to start: {error}"),
                                        ),
                                        Cost::default(),
                                    )
                                } else {
                                    match receive.recv_timeout(Duration::from_micros(
                                        deadline.remaining(clock.mono_now()).as_micros(),
                                    )) {
                                        Ok((result, cost)) => (result, cost),
                                        Err(mpsc::RecvTimeoutError::Timeout) => (
                                            TaskResult::over_budget(wall, name),
                                            Cost {
                                                wall_micros: clock
                                                    .mono_now()
                                                    .as_micros()
                                                    .saturating_sub(now.as_micros()),
                                                cpu_micros: 0,
                                            },
                                        ),
                                        Err(mpsc::RecvTimeoutError::Disconnected) => (
                                            TaskResult::busy(wall, "worker failed"),
                                            Cost::default(),
                                        ),
                                    }
                                }
                            }
                        }
                    };
                    match outcomes.lock() {
                        Ok(mut outcomes) => {
                            outcomes.push((index, TaskOutcome { name, result, cost }))
                        }
                        Err(_) => {
                            lock_failed.store(true, Ordering::SeqCst);
                            break;
                        }
                    }
                }
            });
        }
    });
    if lock_failed.load(Ordering::SeqCst) {
        return Err("tick dispatch lock poisoned".into());
    }
    let mut outcomes = Arc::try_unwrap(outcomes)
        .map_err(|_| "tick dispatchers still hold outcomes")?
        .into_inner()
        .map_err(|_| "tick outcomes lock poisoned")?;
    outcomes.sort_by_key(|(index, _)| *index);
    Ok(outcomes.into_iter().map(|(_, outcome)| outcome).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overrun_reports_before_worker_exits_and_retains_lease() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let directory = provenant_config::private_directory(&root.join("tick"), true).unwrap();
        let lock = super::super::tick_lock(&directory).unwrap().unwrap();
        let leases = TaskLeases::new(root).with_tick_lock(Arc::new(lock));
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release = Mutex::new(release_rx);
        let calls = Arc::new(AtomicUsize::new(0));
        let worker_calls = Arc::clone(&calls);
        let task = TaskDef::new(
            "graphs",
            true,
            DurationMicros::from_micros(50_000),
            move |_| {
                worker_calls.fetch_add(1, Ordering::SeqCst);
                started_tx.send(()).unwrap();
                release.lock().unwrap().recv().unwrap();
                TaskResult::sample(crate::tick::test_wall())
            },
        );
        let clock = provenant_os::clock::SystemClock;
        let outcomes = run_tasks(
            vec![task],
            1,
            &leases,
            &clock,
            crate::tick::test_wall(),
            "first",
        )
        .unwrap();
        started_rx.recv().unwrap();
        assert_eq!(outcomes[0].result.state, "over_budget");
        let second = TaskDef::new("graphs", true, DurationMicros::from_micros(50_000), |_| {
            panic!("lease must exclude the second tick")
        });
        let outcomes = run_tasks(
            vec![second],
            1,
            &leases,
            &clock,
            crate::tick::test_wall(),
            "second",
        )
        .unwrap();
        assert_eq!(outcomes[0].result.state, "busy");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        drop(leases);
        assert!(super::super::tick_lock(&directory).unwrap().is_none());
        release_tx.send(()).unwrap();
    }

    #[test]
    fn concurrent_ticks_share_the_host_lease() {
        let temp = tempfile::tempdir().unwrap();
        let leases = TaskLeases::new(temp.path().to_owned());
        let first_leases = leases.clone();
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release = Mutex::new(release_rx);
        let first = std::thread::spawn(move || {
            let task = TaskDef::new(
                "graphs",
                true,
                DurationMicros::from_seconds(5).unwrap(),
                move |_| {
                    started_tx.send(()).unwrap();
                    release.lock().unwrap().recv().unwrap();
                    TaskResult::sample(crate::tick::test_wall())
                },
            );
            run_tasks(
                vec![task],
                1,
                &first_leases,
                &provenant_os::clock::SystemClock,
                crate::tick::test_wall(),
                "first",
            )
            .unwrap()
        });
        started_rx.recv().unwrap();
        let task = TaskDef::new(
            "graphs",
            true,
            DurationMicros::from_seconds(5).unwrap(),
            |_| panic!("already leased"),
        );
        let second = run_tasks(
            vec![task],
            1,
            &leases,
            &provenant_os::clock::SystemClock,
            crate::tick::test_wall(),
            "second",
        )
        .unwrap();
        assert_eq!(second[0].result.state, "busy");
        release_tx.send(()).unwrap();
        assert_eq!(first.join().unwrap()[0].result.state, "observed");
    }

    #[test]
    fn cursor_rotates_and_prioritises_retry() {
        let due: Vec<String> = (0..5).map(|i| i.to_string()).collect();
        let mut cursor = Cursor::default();
        let mut visited = Vec::new();
        for _ in 0..3 {
            for key in cursor.order(&due).into_iter().take(2) {
                cursor.advance(&key, false);
                visited.push(key);
            }
        }
        assert_eq!(&visited[..5], &due);
        cursor.advance("2", true);
        assert_eq!(cursor.order(&due)[0], "2");
    }
    // A subject that fails every visit must not take the pass from the rest: it
    // rests until its record changes, and a rest from a clock gone back is ignored.
    #[test]
    fn a_resting_subject_yields_the_pass_and_wakes_when_its_record_changes() {
        let due: Vec<String> = (0..4).map(|i| i.to_string()).collect();
        let start = WallTime::from_micros(1_000_000_000_000).unwrap();
        let after = |seconds: u64| {
            start
                .checked_add(DurationMicros::from_seconds(seconds).unwrap())
                .unwrap()
        };
        let mut cursor = Cursor::default();
        let mut visits = std::collections::BTreeMap::<String, u32>::new();
        for pass in 0..40_u64 {
            let now = after(pass * 60);
            let mut room = 2;
            for key in cursor.order(&due) {
                if room == 0 {
                    break;
                }
                if cursor.skip_if_resting(&key, now, "same") {
                    continue;
                }
                room -= 1;
                *visits.entry(key.clone()).or_default() += 1;
                let visit = if key == "0" {
                    Visit::Stuck
                } else {
                    Visit::Advanced
                };
                cursor.finish(&key, now, "same".into(), visit, false);
            }
        }
        assert!(visits["0"] <= 8, "{visits:?}");
        for key in ["1", "2", "3"] {
            assert!(visits[key] >= 20, "{visits:?}");
        }
        let now = after(40 * 60);
        cursor.finish("0", now, "before".into(), Visit::Stuck, false);
        assert!(cursor.is_resting("0", now, "before"));
        assert!(!cursor.is_resting("0", now, "after"));
        assert!(!cursor.is_resting("0", after(40 * 60 + REST_SECONDS), "before"));
        // A rest dated further ahead than one rest was set by a clock that moved back.
        assert!(!cursor.is_resting("0", after(30 * 60), "before"));
        cursor.forget_but(&["1".into()]);
        assert!(!cursor.is_resting("0", now, "before"));
    }
    // Only a visit that advanced nothing rests; progress is never held back, and a save
    // made during a visit ends its rest because the stamp is the one taken before it.
    #[test]
    fn only_a_visit_that_advanced_nothing_rests() {
        let now = WallTime::from_micros(1_000_000_000_000).unwrap();
        let after = |seconds: u64| {
            now.checked_add(DurationMicros::from_seconds(seconds).unwrap())
                .unwrap()
        };
        let due = ["a".to_owned(), "k".to_owned()];
        let finished = |visit, overran| {
            let mut cursor = Cursor::default();
            cursor.finish("k", now, "s".into(), visit, overran);
            let retried = cursor.order(&due)[0] == "k";
            (cursor, retried)
        };
        for (visit, overran, rests, retried) in [
            (Visit::Advanced, true, false, true),
            (Visit::Advanced, false, false, false),
            (Visit::Busy, false, false, true),
            (Visit::Nothing, false, false, false),
            (Visit::Stuck, false, true, false),
            (Visit::Transient, false, true, false),
            (Visit::Busy, true, true, false),
            (Visit::Nothing, true, true, false),
        ] {
            let (cursor, was_retried) = finished(visit, overran);
            assert_eq!(
                cursor.is_resting("k", now, "s"),
                rests,
                "{visit:?} {overran}"
            );
            assert_eq!(was_retried, retried, "{visit:?} {overran}");
        }
        let (cursor, _) = finished(Visit::Stuck, false);
        assert!(cursor.is_resting("k", after(REST_SECONDS - 1), "s"));
        assert!(!cursor.is_resting("k", after(REST_SECONDS), "s"));
        let (cursor, _) = finished(Visit::Transient, false);
        assert!(cursor.is_resting("k", after(TRANSIENT_REST_SECONDS - 1), "s"));
        assert!(!cursor.is_resting("k", after(TRANSIENT_REST_SECONDS), "s"));
        const { assert!(TRANSIENT_REST_SECONDS < REST_SECONDS) };
        // The record changed during the visit: its stamp no longer matches, so no rest.
        let (cursor, _) = finished(Visit::Stuck, true);
        assert!(!cursor.is_resting("k", now, "saved during the visit"));
        // Progress clears an earlier rest.
        let (mut cursor, _) = finished(Visit::Stuck, false);
        cursor.finish("k", after(1), "s".into(), Visit::Advanced, false);
        assert!(!cursor.is_resting("k", after(1), "s"));
    }
    // A subject waiting for a deadline rests until it, and never longer than
    // one subject rest.
    #[test]
    fn a_deadline_rest_ends_at_its_deadline_or_the_subject_rest() {
        let now = WallTime::from_micros(1_000_000_000_000).unwrap();
        let after = |seconds: u64| {
            now.checked_add(DurationMicros::from_seconds(seconds).unwrap())
                .unwrap()
        };
        let mut cursor = Cursor::default();
        cursor.finish("k", now, "s".into(), Visit::StuckUntil(after(60)), false);
        assert!(cursor.is_resting("k", after(59), "s"));
        assert!(!cursor.is_resting("k", after(60), "s"));
        let mut cursor = Cursor::default();
        cursor.finish("k", now, "s".into(), Visit::StuckUntil(after(600)), false);
        assert!(cursor.is_resting("k", after(REST_SECONDS - 1), "s"));
        assert!(!cursor.is_resting("k", after(REST_SECONDS), "s"));
        // Overrunning the subject budget never rests past the deadline either.
        let mut cursor = Cursor::default();
        cursor.finish("k", now, "s".into(), Visit::StuckUntil(after(60)), true);
        assert!(cursor.is_resting("k", after(59), "s"));
        assert!(!cursor.is_resting("k", after(60), "s"));
        let mut cursor = Cursor::default();
        cursor.finish("k", now, "s".into(), Visit::StuckUntil(after(600)), true);
        assert!(cursor.is_resting("k", after(REST_SECONDS - 1), "s"));
        assert!(!cursor.is_resting("k", after(REST_SECONDS), "s"));
    }
    #[test]
    fn a_task_reports_its_wall_and_thread_cpu() {
        let temp = tempfile::tempdir().unwrap();
        let leases = TaskLeases::new(temp.path().to_owned());
        let clock = provenant_os::clock::SystemClock;
        let worker_clock = clock.clone();
        let task = TaskDef::new(
            "graphs",
            true,
            DurationMicros::from_seconds(5).unwrap(),
            move |_| {
                let started = worker_clock.mono_now();
                while worker_clock
                    .mono_now()
                    .as_micros()
                    .saturating_sub(started.as_micros())
                    < 10_000
                {
                    std::hint::spin_loop();
                }
                TaskResult::sample(crate::tick::test_wall())
            },
        );
        let outcomes = run_tasks(
            vec![task],
            1,
            &leases,
            &clock,
            crate::tick::test_wall(),
            "first",
        )
        .unwrap();
        assert!(outcomes[0].cost.wall_micros >= 10_000);
        assert!(outcomes[0].cost.cpu_micros > 0);
        // Thread CPU and wall come from different clocks, so each sampled
        // delta carries up to one tick of its clock's resolution.
        let resolution = provenant_os::sys::resources::thread_cpu_resolution_micros()
            .saturating_add(provenant_os::sys::resources::monotonic_resolution_micros());
        assert!(
            outcomes[0].cost.cpu_micros <= outcomes[0].cost.wall_micros.saturating_add(resolution),
            "cpu {} exceeds wall {} beyond clock resolution {resolution}",
            outcomes[0].cost.cpu_micros,
            outcomes[0].cost.wall_micros
        );
    }
    #[test]
    fn task_summary_contains_every_registry_entry() {
        let names = ["settlement", "graphs", "forge_events", "gc", "steward"];
        let rows: Vec<super::super::Task> = names
            .iter()
            .map(|name| super::super::Task {
                task: name,
                state: "observed".into(),
                error: None,
                diagnostic: None,
                wall_micros: 0,
                cpu_micros: 0,
            })
            .collect();
        let summary = super::super::task_summary(&rows);
        for name in names {
            assert!(summary.contains(&format!("{name}=observed")));
        }
    }
}
