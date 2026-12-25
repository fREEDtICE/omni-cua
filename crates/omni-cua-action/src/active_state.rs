use async_trait::async_trait;
use omni_cua_failpoints::{omni_fail_point, omni_fail_point_return};
use omni_cua_protocol::{AtomErrorCode, AtomOp, AtomReceipt, KeyCode, PointerButton};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::sync::Notify;

/// Execution error emitted by an OS-native `ActionDriver`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ActionExecError {
    #[error("{code:?}: {message}")]
    Driver {
        code: AtomErrorCode,
        message: String,
    },
    #[error("batch aborted by emergency_stop")]
    EmergencyStopped,
}

/// Narrow OS driver trait implementing ONLY the 13 orthogonal `AtomOp` primitives.
#[async_trait]
pub trait ActionDriver: Send + Sync {
    /// Reject unsupported inputs synchronously, before a Down creates a release obligation.
    fn validate_down(&self, _op: &AtomOp) -> Result<(), ActionExecError> {
        Ok(())
    }

    async fn execute_atom(&self, op: &AtomOp) -> Result<Option<String>, ActionExecError>;
}

/// Tracks every currently held keyboard key and pointer contact so `emergency_stop()`,
/// async cancellation, or mid-batch failures NEVER leave stuck keys or stuck drags behind.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ActiveState {
    held_keys: BTreeSet<KeyCode>,
    held_pointers: BTreeSet<(u8, PointerButton)>,
}

impl ActiveState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_executed(&mut self, op: &AtomOp) {
        match op {
            AtomOp::KeyDown { key } => {
                self.held_keys.insert(key.clone());
            }
            AtomOp::KeyUp { key } => {
                self.held_keys.remove(key);
            }
            AtomOp::PointerDown { button, pointer_id } => {
                self.held_pointers.insert((*pointer_id, *button));
            }
            AtomOp::PointerUp { button, pointer_id } => {
                self.held_pointers.remove(&(*pointer_id, *button));
            }
            _ => {}
        }
    }

    /// Conservatively marks `Down` atoms as held BEFORE issuing the OS call so a mid-`.await`
    /// cancellation or racing `emergency_stop()` will always emit a compensating `Up`.
    pub fn record_down_intent(&mut self, op: &AtomOp) {
        match op {
            AtomOp::KeyDown { key } => {
                self.held_keys.insert(key.clone());
            }
            AtomOp::PointerDown { button, pointer_id } => {
                self.held_pointers.insert((*pointer_id, *button));
            }
            _ => {}
        }
    }

    /// Marks `Up` atoms released ONLY AFTER the OS driver confirms release.
    pub fn record_up_confirmed(&mut self, op: &AtomOp) {
        match op {
            AtomOp::KeyUp { key } => {
                self.held_keys.remove(key);
            }
            AtomOp::PointerUp { button, pointer_id } => {
                self.held_pointers.remove(&(*pointer_id, *button));
            }
            _ => {}
        }
    }

    pub fn is_clean(&self) -> bool {
        self.held_keys.is_empty() && self.held_pointers.is_empty()
    }

    pub fn held_key_count(&self) -> usize {
        self.held_keys.len()
    }

    pub fn held_pointer_count(&self) -> usize {
        self.held_pointers.len()
    }

    /// Drains all currently held pointers and keys into deterministic compensating `Up` atoms.
    pub fn drain_release_ops(&mut self) -> Vec<AtomOp> {
        let mut ops = Vec::with_capacity(self.held_pointers.len() + self.held_keys.len());
        let pointers: Vec<(u8, PointerButton)> = std::mem::take(&mut self.held_pointers)
            .into_iter()
            .collect();
        for (pointer_id, button) in pointers.into_iter().rev() {
            ops.push(AtomOp::PointerUp { button, pointer_id });
        }
        let keys: Vec<KeyCode> = std::mem::take(&mut self.held_keys).into_iter().collect();
        for key in keys.into_iter().rev() {
            ops.push(AtomOp::KeyUp { key });
        }
        ops
    }
}

/// Decrements `in_flight` and wakes waiters unconditionally when a spawned cleanup task finishes.
struct CleanupCounterGuard {
    in_flight: Arc<AtomicUsize>,
    done_notify: Arc<Notify>,
}

impl Drop for CleanupCounterGuard {
    fn drop(&mut self) {
        if self.in_flight.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.done_notify.notify_waiters();
        }
    }
}

/// Atomically drains `active_state` AND increments `in_flight_cleanups` while holding the mutex,
/// eliminating any TOCTOU window where `emergency_stop()` or `is_state_clean()` could observe both
/// empty `active_state` and `in_flight_cleanups == 0`.
///
/// If no Tokio runtime handle is available (neither captured nor current), leaves `active_state`
/// untouched so a later `emergency_stop()` can still release all held keys/pointers.
fn spawn_non_cancellable_release<D: ActionDriver + 'static>(
    driver: &Arc<D>,
    active_state: &Arc<StdMutex<ActiveState>>,
    in_flight_cleanups: &Arc<AtomicUsize>,
    cleanup_done_notify: &Arc<Notify>,
    captured_handle: Option<&tokio::runtime::Handle>,
) {
    let (handle, release_ops, counter_guard) = {
        let mut state = lock_active(active_state);
        if state.is_clean() {
            return;
        }
        let Some(handle) = captured_handle
            .cloned()
            .or_else(|| tokio::runtime::Handle::try_current().ok())
        else {
            // Never discard held inputs if dropped outside any Tokio runtime context.
            return;
        };
        in_flight_cleanups.fetch_add(1, Ordering::SeqCst);
        let counter_guard = CleanupCounterGuard {
            in_flight: Arc::clone(in_flight_cleanups),
            done_notify: Arc::clone(cleanup_done_notify),
        };
        let release_ops = state.drain_release_ops();
        (handle, release_ops, counter_guard)
    };

    let driver = Arc::clone(driver);
    let active_state = Arc::clone(active_state);
    handle.spawn(async move {
        let _guard = counter_guard;
        // A failing probe must never abandon inputs already drained from ActiveState.
        // On return or panic, finish this and all remaining releases without more probes.
        #[cfg(feature = "failpoints")]
        let mut probe = Ok(None);
        for op in &release_ops {
            #[cfg(feature = "failpoints")]
            if matches!(probe, Ok(None)) {
                probe = std::panic::catch_unwind(|| {
                    omni_fail_point_return!(
                        "action::emergency_stop::during_release",
                        "release fault"
                    )
                });
            }
            if driver.execute_atom(op).await.is_err() {
                // Preserve unconfirmed releases for the next stop. Keep trying the remaining inputs.
                let mut state = lock_active(&active_state);
                match op {
                    AtomOp::PointerUp { pointer_id, button } => {
                        state.held_pointers.insert((*pointer_id, *button));
                    }
                    AtomOp::KeyUp { key } => {
                        state.held_keys.insert(key.clone());
                    }
                    _ => {}
                }
            }
        }
        // Preserve the injected panic after every Up has been sent or re-queued.
        #[cfg(feature = "failpoints")]
        if let Err(payload) = probe {
            std::panic::resume_unwind(payload);
        }
    });
}

/// Synchronous RAII guard attached to every `execute_batch` future.
///
/// Captures the Tokio runtime handle at entry and stays armed until cleanup is handed off
/// (or the batch finishes cleanly), so `timeout`, `select!`, task abort, or even dropping the
/// future on a non-Tokio OS thread still dispatches compensating `PointerUp`/`KeyUp` calls.
struct BatchDropGuard<D: ActionDriver + 'static> {
    driver: Arc<D>,
    active_state: Arc<StdMutex<ActiveState>>,
    in_flight_cleanups: Arc<AtomicUsize>,
    cleanup_done_notify: Arc<Notify>,
    runtime_handle: Option<tokio::runtime::Handle>,
    armed: bool,
}

impl<D: ActionDriver + 'static> BatchDropGuard<D> {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl<D: ActionDriver + 'static> Drop for BatchDropGuard<D> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        spawn_non_cancellable_release(
            &self.driver,
            &self.active_state,
            &self.in_flight_cleanups,
            &self.cleanup_done_notify,
            self.runtime_handle.as_ref(),
        );
    }
}

fn lock_active(m: &StdMutex<ActiveState>) -> std::sync::MutexGuard<'_, ActiveState> {
    match m.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Coordinates atomic batch execution with monotonic `stop_epoch`, interruptible `Sleep`,
/// TOCTOU-safe pre-await state tracking, and linearizable non-cancellable zero-stuck-keys recovery.
#[derive(Debug)]
pub struct BatchRunner<D> {
    driver: Arc<D>,
    active_state: Arc<StdMutex<ActiveState>>,
    in_flight_cleanups: Arc<AtomicUsize>,
    cleanup_done_notify: Arc<Notify>,
    stop_epoch: Arc<AtomicU64>,
    stop_notify: Arc<Notify>,
}

impl<D: ActionDriver + 'static> BatchRunner<D> {
    pub fn new(driver: Arc<D>) -> Self {
        Self {
            driver,
            active_state: Arc::new(StdMutex::new(ActiveState::new())),
            in_flight_cleanups: Arc::new(AtomicUsize::new(0)),
            cleanup_done_notify: Arc::new(Notify::new()),
            stop_epoch: Arc::new(AtomicU64::new(0)),
            stop_notify: Arc::new(Notify::new()),
        }
    }

    /// Linearizably returns `true` ONLY when no keys/pointers are tracked as held AND all
    /// compensating OS release tasks have completed (holds short synchronous lock, never across `.await`).
    pub async fn is_state_clean(&self) -> bool {
        let state = lock_active(&self.active_state);
        state.is_clean() && self.in_flight_cleanups.load(Ordering::SeqCst) == 0
    }

    /// Waits until every non-cancellable cleanup task spawned by errors, drops, or
    /// `emergency_stop()` has finished executing all compensating `PointerUp`/`KeyUp` ops.
    pub async fn drain_pending_cleanups(&self) {
        loop {
            let notified = self.cleanup_done_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.in_flight_cleanups.load(Ordering::SeqCst) == 0 {
                return;
            }
            notified.await;
        }
    }

    /// Executes a batch sequentially; any mid-batch failure, async cancellation, or
    /// `emergency_stop()` hands off release ops to a non-cancellable cleanup task and awaits it.
    pub async fn execute_batch(
        &self,
        batch: &[AtomOp],
    ) -> Result<Vec<AtomReceipt>, ActionExecError> {
        let my_epoch = self.stop_epoch.load(Ordering::SeqCst);
        let mut guard = BatchDropGuard {
            driver: Arc::clone(&self.driver),
            active_state: Arc::clone(&self.active_state),
            in_flight_cleanups: Arc::clone(&self.in_flight_cleanups),
            cleanup_done_notify: Arc::clone(&self.cleanup_done_notify),
            runtime_handle: tokio::runtime::Handle::try_current().ok(),
            armed: true,
        };
        let mut receipts = Vec::with_capacity(batch.len());

        for (index, op) in batch.iter().enumerate() {
            if self.stop_epoch.load(Ordering::SeqCst) != my_epoch {
                self.handoff_and_disarm(&mut guard);
                self.drain_pending_cleanups().await;
                return Err(ActionExecError::EmergencyStopped);
            }

            omni_fail_point!("action::batch::mid_drag_pause");
            let before_error =
                omni_fail_point_return!("action::batch::before_atom_exec", "injected atom failure");

            if self.stop_epoch.load(Ordering::SeqCst) != my_epoch {
                self.handoff_and_disarm(&mut guard);
                self.drain_pending_cleanups().await;
                return Err(ActionExecError::EmergencyStopped);
            }

            if let Some(reason) = before_error.or_else(|| {
                omni_fail_point_return!("action::batch::mid_batch_error", "injected driver failure")
            }) {
                self.handoff_and_disarm(&mut guard);
                self.drain_pending_cleanups().await;
                return Err(ActionExecError::Driver {
                    code: AtomErrorCode::InternalError,
                    message: reason,
                });
            }

            let started = Instant::now();

            // Interruptible timing atom: aborts immediately on emergency_stop().
            if let AtomOp::Sleep { ms } = op {
                let notified = self.stop_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.stop_epoch.load(Ordering::SeqCst) != my_epoch {
                    self.handoff_and_disarm(&mut guard);
                    self.drain_pending_cleanups().await;
                    return Err(ActionExecError::EmergencyStopped);
                }
                tokio::select! {
                    biased;
                    () = &mut notified => {
                        self.handoff_and_disarm(&mut guard);
                        self.drain_pending_cleanups().await;
                        return Err(ActionExecError::EmergencyStopped);
                    }
                    () = tokio::time::sleep(Duration::from_millis(u64::from(*ms))) => {}
                }
                let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(0);
                receipts.push(AtomReceipt {
                    index,
                    op: op.op_name().to_string(),
                    ok: true,
                    elapsed_ms,
                    error_code: None,
                    error_message: None,
                    clipboard_text: None,
                });
                continue;
            }

            if matches!(op, AtomOp::KeyDown { .. } | AtomOp::PointerDown { .. }) {
                if let Err(err) = self.driver.validate_down(op) {
                    self.handoff_and_disarm(&mut guard);
                    self.drain_pending_cleanups().await;
                    return Err(err);
                }
                // Once execution can reach the OS, cancellation must compensate even mid-await.
                lock_active(&self.active_state).record_down_intent(op);
            }

            let notified = self.stop_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.stop_epoch.load(Ordering::SeqCst) != my_epoch {
                self.handoff_and_disarm(&mut guard);
                self.drain_pending_cleanups().await;
                return Err(ActionExecError::EmergencyStopped);
            }

            let exec_res = tokio::select! {
                biased;
                () = &mut notified => {
                    lock_active(&self.active_state).record_down_intent(op);
                    self.handoff_and_disarm(&mut guard);
                    self.drain_pending_cleanups().await;
                    return Err(ActionExecError::EmergencyStopped);
                }
                res = self.driver.execute_atom(op) => res,
            };

            if self.stop_epoch.load(Ordering::SeqCst) != my_epoch {
                lock_active(&self.active_state).record_down_intent(op);
                self.handoff_and_disarm(&mut guard);
                self.drain_pending_cleanups().await;
                return Err(ActionExecError::EmergencyStopped);
            }

            match exec_res {
                Ok(clipboard_text) => {
                    lock_active(&self.active_state).record_up_confirmed(op);
                    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(0);
                    receipts.push(AtomReceipt {
                        index,
                        op: op.op_name().to_string(),
                        ok: true,
                        elapsed_ms,
                        error_code: None,
                        error_message: None,
                        clipboard_text,
                    });
                }
                Err(err) => {
                    self.handoff_and_disarm(&mut guard);
                    self.drain_pending_cleanups().await;
                    return Err(err);
                }
            }
        }

        guard.disarm();
        Ok(receipts)
    }

    /// Monotonically advances `stop_epoch`, wakes sleeping/in-flight batches, spawns
    /// non-cancellable release ops for any held inputs, and awaits ALL in-flight cleanups.
    pub async fn emergency_stop(&self) {
        self.stop_epoch.fetch_add(1, Ordering::SeqCst);
        self.stop_notify.notify_waiters();
        spawn_non_cancellable_release(
            &self.driver,
            &self.active_state,
            &self.in_flight_cleanups,
            &self.cleanup_done_notify,
            None,
        );
        self.drain_pending_cleanups().await;
    }

    fn handoff_and_disarm(&self, guard: &mut BatchDropGuard<D>) {
        spawn_non_cancellable_release(
            &self.driver,
            &self.active_state,
            &self.in_flight_cleanups,
            &self.cleanup_done_notify,
            guard.runtime_handle.as_ref(),
        );
        guard.disarm();
    }
}
