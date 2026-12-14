//! Admission: the gate that lets `restore` / `switch` stop **new** opens while it changes the view (S3 card §3).
//!
//! # Why counting handles before the change is not enough
//!
//! "Count the handles, and if there are none, restore" has a window: between the count and the publication gate, an `Open` callback can resolve a path against
//! the **old** view and be about to register a handle. After the restore that handle names an object that no longer exists. The publication gate cannot stop
//! it — the callback's read lock was released when the path was resolved, and the handle is registered afterwards.
//!
//! So "check" and "prevent new opens" have to happen **under one lock**, and that lock has to cover resolve **and** register. That is this type: a thread that
//! is admitted holds a ticket for the whole callback, and a quiesce is complete only when every ticket is back.
//!
//! # Two ways to be in the way
//!
//! - **Paused** (restore): arrivals **wait**. A restore does not need the dispatcher, so waiting cannot deadlock — the opener is merely slower.
//! - **Closing** (switch): arrivals **fail immediately**. Switching unmounts, and unmounting waits for the dispatcher to exit; an opener that waited would be a
//!   deadlock. Windows behaves the same way on a volume that is being dismounted.
//!
//! Both are deliberate, and neither is a fallback: they are the difference between an operation that ends and one that hangs.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

const MODE_SHIFT: u32 = 62;
const COUNT_MASK: u64 = (1u64 << MODE_SHIFT) - 1;
const MODE_OPEN: u64 = 0;
const MODE_PAUSED: u64 = 1;
const MODE_CLOSING: u64 = 2;

#[inline]
fn admission_to_mode(admission: Admission) -> u64 {
    match admission {
        Admission::Open => MODE_OPEN,
        Admission::Paused => MODE_PAUSED,
        Admission::Closing => MODE_CLOSING,
    }
}

#[inline]
fn mode_to_admission(mode: u64) -> Admission {
    match mode {
        MODE_PAUSED => Admission::Paused,
        MODE_CLOSING => Admission::Closing,
        _ => Admission::Open,
    }
}

/// Whether new opens are allowed in right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admission {
    /// Normal: every open is admitted immediately.
    Open,
    /// A `restore` is running: opens **wait** until it is done.
    Paused,
    /// A `switch` is running: opens **fail** immediately, because the volume is going away.
    Closing,
}

/// What a caller wants to do, which decides how arrivals are treated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuiesceKind {
    /// `restore`: arrivals wait.
    Restore,
    /// `switch`: arrivals fail.
    Switch,
}

impl QuiesceKind {
    fn state(self) -> Admission {
        match self {
            Self::Restore => Admission::Paused,
            Self::Switch => Admission::Closing,
        }
    }
}

/// Why an open was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// A `switch` is running: the volume is going away, and waiting would deadlock the unmount.
    Closing,
}

/// The admission gate. One per mounted adapter.
///
/// Packs `(mode: 2 bits, in_flight: 62 bits)` into a single `AtomicU64` so the hot `admit()` /
/// `Ticket::drop()` path is completely lock-free (zero `Mutex` lock and zero `Condvar::notify_all`
/// while the gate is `Open`). `wait_lock` + `changed` are touched only during `quiesce()`.
#[derive(Debug)]
pub struct Gatekeeper {
    packed: AtomicU64,
    wait_lock: Mutex<()>,
    changed: Condvar,
}

/// A ticket held for the duration of one path-entering callback.
///
/// Dropping it is what lets a quiesce finish, so it must be held for the **whole** callback — resolve, backend call, and handle registration included.
#[derive(Debug)]
pub struct Ticket<'a> {
    gate: &'a Gatekeeper,
}

impl Drop for Ticket<'_> {
    fn drop(&mut self) {
        let prev = self.gate.packed.fetch_sub(1, Ordering::AcqRel);
        // Only wake waiters when a quiesce is actively waiting (mode != Open) and this ticket
        // brought `in_flight` to zero. Taking `wait_lock` prevents lost wakeups with `wait_timeout`.
        if (prev >> MODE_SHIFT) != MODE_OPEN && (prev & COUNT_MASK) == 1 {
            let _guard = self
                .gate
                .wait_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.gate.changed.notify_all();
        }
    }
}

/// Proof that no open is in flight and none will be admitted until this is dropped.
#[derive(Debug)]
pub struct Quiesced<'a> {
    gate: &'a Gatekeeper,
}

impl Drop for Quiesced<'_> {
    fn drop(&mut self) {
        let _guard = self
            .gate
            .wait_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Back to `Open` only from the state this guard set: preserve any `in_flight` bits.
        let mut cur = self.gate.packed.load(Ordering::Acquire);
        while (cur >> MODE_SHIFT) != MODE_OPEN {
            match self.gate.packed.compare_exchange_weak(
                cur,
                cur & COUNT_MASK,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
        drop(_guard);
        self.gate.changed.notify_all();
    }
}

/// The outcome of asking the mount to quiesce.
#[derive(Debug)]
pub enum Quiesce<'a> {
    /// No open is in flight, and none will be admitted until the guard drops.
    Quiesced(Quiesced<'a>),
    /// A **file** handle is still open: the operation would pull the object out from under it.
    ///
    /// Directories are reported but do not block (D8 = B): the shell that started the command holds one, and a stale directory view loses no data.
    HandlesOpen {
        /// Open file handles — the blocking kind.
        files: usize,
        /// Open directory handles — reported, not blocking.
        dirs: usize,
    },
    /// The in-flight opens did not come back in time.
    TimedOut {
        /// How many were still in flight when the wait expired.
        in_flight: usize,
    },
}

impl Gatekeeper {
    /// A gate that admits everything.
    #[must_use]
    pub fn new() -> Self {
        Self {
            packed: AtomicU64::new(MODE_OPEN << MODE_SHIFT),
            wait_lock: Mutex::new(()),
            changed: Condvar::new(),
        }
    }

    fn set_mode(&self, mode: u64) {
        let mut cur = self.packed.load(Ordering::Acquire);
        loop {
            let next = (mode << MODE_SHIFT) | (cur & COUNT_MASK);
            match self
                .packed
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
    }

    /// What the gate says right now (for assertions and for the message a refusal carries).
    #[must_use]
    pub fn admission(&self) -> Admission {
        mode_to_admission(self.packed.load(Ordering::Acquire) >> MODE_SHIFT)
    }

    /// Takes a ticket for one path-entering callback.
    ///
    /// # Errors
    ///
    /// [`Refused::Closing`] when a `switch` is running: the volume is going away, so the open must fail rather than wait.
    pub fn admit(&self) -> Result<Ticket<'_>, Refused> {
        loop {
            // Lock-free fast path: atomically verify `mode == Open` and increment `in_flight`.
            let mut cur = self.packed.load(Ordering::Acquire);
            while (cur >> MODE_SHIFT) == MODE_OPEN {
                match self.packed.compare_exchange_weak(
                    cur,
                    cur + 1,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => return Ok(Ticket { gate: self }),
                    Err(actual) => cur = actual,
                }
            }

            // Slow path: gate is `Paused` or `Closing`.
            let mut guard = self
                .wait_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            loop {
                match self.packed.load(Ordering::Acquire) >> MODE_SHIFT {
                    MODE_OPEN => break,
                    MODE_CLOSING => return Err(Refused::Closing),
                    // **Waiting** is safe here because a restore never needs the dispatcher, and it is what makes a `restore` observable as "the open arrived during
                    // it and then landed in the new view" rather than as an error the caller has to retry.
                    _ => {
                        guard = self
                            .changed
                            .wait(guard)
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                    }
                }
            }
        }
    }

    /// Stops new opens, waits for the ones in flight, and then decides based on **file** handles.
    ///
    /// `counts` is injected rather than reaching into the handle table: the rule is this module's, the table is the adapter's, and a caller that passes the
    /// wrong counter object still has to satisfy the same rule at the call site.
    pub fn quiesce(
        &self,
        kind: QuiesceKind,
        counts: impl Fn() -> (usize, usize),
        wait: Duration,
    ) -> Quiesce<'_> {
        let deadline = Instant::now() + wait;
        let mut guard = self
            .wait_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.set_mode(admission_to_mode(kind.state()));

        loop {
            let in_flight = (self.packed.load(Ordering::Acquire) & COUNT_MASK) as usize;
            if in_flight == 0 {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.set_mode(MODE_OPEN);
                drop(guard);
                self.changed.notify_all();
                return Quiesce::TimedOut { in_flight };
            }
            let (next, _timeout) = self
                .changed
                .wait_timeout(guard, remaining.min(Duration::from_millis(50)))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard = next;
        }
        drop(guard);

        let (files, dirs) = counts();
        if files > 0 {
            // **Restored before returning**: a refusal must leave the mount exactly as it was, or the next open would hang on a gate nobody will reopen.
            let guard = self
                .wait_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.set_mode(MODE_OPEN);
            drop(guard);
            self.changed.notify_all();
            return Quiesce::HandlesOpen { files, dirs };
        }
        Quiesce::Quiesced(Quiesced { gate: self })
    }
}

impl Default for Gatekeeper {
    fn default() -> Self {
        Self::new()
    }
}
