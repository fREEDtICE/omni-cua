use super::*;

type Cancellation = (watch::Receiver<bool>, watch::Receiver<bool>);

type Check = Arc<dyn Fn() -> bool + Send + Sync>;

#[derive(Clone)]
enum Input {
    Session(Option<Cancellation>, Option<Check>, Arc<Held>),
    Hosted(watch::Receiver<u64>, u64),
}

impl Input {
    fn mcp(&self) -> bool {
        matches!(self, Self::Session(_, Some(_), _))
    }

    fn cancelled(&self) -> bool {
        match self {
            Self::Session(Some((a, b)), check, _) => {
                *a.borrow() || *b.borrow() || check.as_ref().is_some_and(|check| !check())
            }
            Self::Session(None, _, _) => false,
            Self::Hosted(retired, serial) => *retired.borrow() >= *serial,
        }
    }
}

// One state transition for local and hosted direct batches. The task
// slot or node admission record serializes execution for an owner.
#[derive(Debug, Default)]
struct Held(Mutex<omni_cua_action::ActiveState>);

impl Held {
    fn active(&self) -> bool {
        !self.0.lock().is_ok_and(|state| state.is_clean())
    }

    fn clear(&self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Default::default();
    }

    fn intent(&self, atoms: &[AtomOp]) {
        let mut held = self.0.lock().unwrap_or_else(|e| e.into_inner());
        for atom in atoms {
            held.record_down_intent(atom);
        }
    }

    async fn execute(
        &self,
        device: &dyn DeviceNode,
        atoms: Vec<AtomOp>,
    ) -> Result<Vec<AtomReceipt>, DeviceNodeError> {
        // Keep down intents across cancellation and partial results.
        let expected: Vec<_> = atoms.iter().map(AtomOp::op_name).collect();
        let mut completed = self.0.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for atom in &atoms {
            completed.record_executed(atom);
        }
        if INPUT
            .try_with(|i| matches!(i, Input::Hosted(..)))
            .unwrap_or(false)
        {
            self.intent(&atoms);
        }
        let result = device.execute_atoms(atoms).await;
        if let Ok(receipts) = &result
            && crate::completion::valid_receipt_names(expected.into_iter(), receipts)
        {
            *self.0.lock().unwrap_or_else(|e| e.into_inner()) = completed;
        }
        result
    }
}

/// One direct-input sequence per hosted device session. Retirement stays
/// visible through adapters, including inside a single synchronous poll.
#[derive(Debug, Default)]
pub struct HostedInput {
    retired: watch::Sender<u64>,
    confirmed: tokio::sync::RwLock<u64>,
    submitted: Mutex<u64>,
    held: Held,
    stop: tokio::sync::Mutex<()>,
}

impl HostedInput {
    /// A completed batch can still own a key or pointer between calls.
    pub fn holds_input(&self) -> bool {
        self.held.active()
    }

    /// A rejected or retired submission must not reach the driver.
    pub async fn run(
        &self,
        device: &dyn DeviceNode,
        id: u64,
        atoms: Vec<AtomOp>,
    ) -> Option<Result<Vec<AtomReceipt>, DeviceNodeError>> {
        let confirmed = self.confirmed.try_read().ok()?;
        let mut retired = self.retired.subscribe();
        // The HTTP decoder reserves zero for unnumbered legacy calls.
        // Give each such call a real sequence so its ordinary stop and
        // later session deletion agree about what has been released.
        let id = {
            let mut submitted = self.submitted.lock().ok()?;
            if *confirmed != *retired.borrow() {
                return None;
            }
            let id = if id == 0 {
                (*submitted).max(*confirmed).checked_add(1)?
            } else {
                id
            };
            if id <= *confirmed {
                return None;
            }
            *submitted = (*submitted).max(id);
            id
        };
        let input = Input::Hosted(retired.clone(), id);
        let result = tokio::select! {
            biased;
            _ = retired.wait_for(|last| *last >= id) => return None,
            result = INPUT.scope(input, self.held.execute(device, atoms)) => result,
        };
        Some(result)
    }

    /// Withdraw all admissions synchronously before unlinking the session.
    pub fn seal(&self) {
        self.retired.send_replace(u64::MAX);
    }

    /// Confirm retirement once. A closed but untouched session must not
    /// release input held by another session on the same device.
    pub async fn stop(&self, device: &dyn DeviceNode, id: u64) -> Result<(), DeviceNodeError> {
        {
            let submitted = self.submitted.lock().unwrap_or_else(|e| e.into_inner());
            let id = if id == 0 { (*submitted).max(1) } else { id };
            self.retired.send_modify(|last| *last = (*last).max(id));
        }
        let _stop = self.stop.lock().await;
        let through = *self.retired.borrow();
        let done = *self.confirmed.read().await;
        if done >= through {
            return Ok(());
        }
        let mut confirmed = if let Ok(idle) = self.confirmed.try_write() {
            idle
        } else {
            device.emergency_stop().await?;
            self.confirmed.write().await
        };
        if through != u64::MAX || *self.submitted.lock().unwrap_or_else(|e| e.into_inner()) > done {
            device.emergency_stop().await?;
        }
        self.held.clear();
        *confirmed = through;
        Ok(())
    }
}

tokio::task_local! {
    // Bind to the device call rather than the constructor. Factories and
    // transparent adapters have the same release contract as direct URLs.
    static INPUT: Input;
    // Never close a peer alias or turn an ordinary emergency stop into DELETE.
    pub(crate) static DELETING: bool;
    // Report unresolved teardown through DeviceNode adapters whose
    // shutdown() has no return value. Only the owning MCP drain observes it.
    pub(crate) static CLEANUP_FAILED: std::cell::Cell<bool>;
}

pub(crate) fn mcp_input() -> bool {
    INPUT.try_with(Input::mcp).unwrap_or(false)
}

// An adapter may suspend before it reaches a driver. Record the intent
// at the actual local or remote device boundary, then recheck admission.
pub(crate) fn before_device(atoms: &[AtomOp]) -> Result<(), DeviceNodeError> {
    let _ = INPUT.try_with(|input| {
        if let Input::Session(_, Some(_), held) = input {
            held.intent(atoms);
        }
    });
    if cancelled() {
        return Err(ActionExecError::EmergencyStopped.into());
    }
    Ok(())
}

pub(crate) fn cancelled() -> bool {
    INPUT.try_with(Input::cancelled).unwrap_or(false)
}

// A background HTTP sender checks both the originating session and the
// current device scope when it actually acquires the right to send.
pub(crate) fn remote_admission() -> impl FnOnce() -> bool + use<> {
    let scope = INPUT.try_with(Clone::clone).ok();
    move || scope.is_some_and(|input| input.mcp() && !input.cancelled())
}

#[derive(Default)]
pub(crate) struct Dispatch {
    held: Arc<Held>,
    poll: tokio::sync::Mutex<()>,
    release: Mutex<Release>,
    input_allowed: Option<Check>,
}

#[derive(Default)]
struct Release {
    pending: usize,
    failed: bool,
}

// A cancelled cleanup is unconfirmed too. An overlapping success cannot
// erase a failure that occurred during that attempt.
struct Attempt<'a> {
    dispatch: &'a Dispatch,
    confirmed: bool,
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        let mut release = self
            .dispatch
            .release
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        release.pending -= 1;
        release.failed |= !self.confirmed;
    }
}

impl Dispatch {
    fn input(&self, cancel: Option<Cancellation>) -> Input {
        Input::Session(cancel, self.input_allowed.clone(), self.held.clone())
    }

    pub(crate) async fn execute(
        &self,
        device: &dyn DeviceNode,
        batch: Vec<AtomOp>,
        cancel: Cancellation,
        current: impl Fn() -> bool,
    ) -> Result<Vec<AtomReceipt>, DeviceNodeError> {
        // Revalidate on every wake and inside the local atom loop. A
        // pending device future may not have submitted its first input yet.
        let mut started = false;
        let mut work = Box::pin(self.held.execute(device, batch));
        let result = INPUT
            .scope(
                self.input(Some(cancel)),
                std::future::poll_fn(|cx| {
                    let Ok(_poll) = self.poll.try_lock() else {
                        return std::task::Poll::Ready(Err(
                            ActionExecError::EmergencyStopped.into()
                        ));
                    };
                    if !current() || cancelled() {
                        return std::task::Poll::Ready(Err(
                            ActionExecError::EmergencyStopped.into()
                        ));
                    }
                    started = true;
                    work.as_mut().poll(cx)
                }),
            )
            .await;
        // A cancelled batch may already be holding input. Register its
        // release before dropping the device future. A peer becoming clean
        // can never discharge this batch's obligation.
        let release = (started && result.is_err() && self.input_allowed.is_some())
            .then(|| self.begin_release());
        drop(work);
        if let Some(attempt) = release {
            let _ = self.confirm(device, attempt).await;
        }
        result
    }

    fn begin_release(&self) -> Attempt<'_> {
        {
            let mut release = self.release.lock().unwrap_or_else(|e| e.into_inner());
            if release.pending == 0 {
                release.failed = false;
            }
            release.pending += 1;
        }
        Attempt {
            dispatch: self,
            confirmed: false,
        }
    }

    pub(crate) async fn stop(&self, device: &dyn DeviceNode) -> Result<(), DeviceNodeError> {
        self.confirm(device, self.begin_release()).await
    }

    async fn confirm(
        &self,
        device: &dyn DeviceNode,
        mut attempt: Attempt<'_>,
    ) -> Result<(), DeviceNodeError> {
        let result = INPUT.scope(self.input(None), self.interrupt(device)).await;
        attempt.confirmed = result.is_ok();
        if attempt.confirmed {
            self.held.clear();
        }
        result
    }

    async fn interrupt(&self, device: &dyn DeviceNode) -> Result<(), DeviceNodeError> {
        // Never wait for an in-progress poll before interrupting it. A
        // synchronous batch may hold keys and run many atoms in one poll.
        if let Ok(_idle) = self.poll.try_lock() {
            return device.emergency_stop().await;
        }
        let interrupted = device.emergency_stop().await;
        // An adapter may already have entered its own synchronous dispatch.
        // Drain that poll and flush any late down intent before acknowledging.
        let _drained = self.poll.lock().await;
        device.emergency_stop().await?;
        interrupted
    }
}

impl SessionBrain {
    pub(crate) fn check_input_with(&mut self, check: impl Fn() -> bool + Send + Sync + 'static) {
        self.dispatch.input_allowed = Some(Arc::new(check));
    }

    pub(crate) fn owns_input(&self) -> bool {
        self.dispatch.held.active()
            || (self.managed.is_some() && self.task_lock.try_lock().is_err())
    }

    pub(crate) fn input_unconfirmed(&self) -> bool {
        let release = self
            .dispatch
            .release
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        release.failed || release.pending != 0
    }

    pub(crate) async fn execute_admitted(
        &self,
        batch: Vec<AtomOp>,
        current: impl Fn() -> bool,
    ) -> Result<Vec<AtomReceipt>, DeviceNodeError> {
        if *self.closed_tx.borrow() {
            return Err(Self::session_closed_err());
        }
        if self.managed.is_some() {
            return Err(DeviceNodeError::ScanFailed(
                "direct input disabled for managed sessions".into(),
            ));
        }
        // Direct HTTP, CLI and MCP writes share the same slot as managed tasks.
        // The managed loop already owns the slot and calls DeviceNode directly.
        let _slot = self.try_acquire_task_slot().ok_or_else(|| {
            DeviceNodeError::ActionFailed(ActionExecError::Driver {
                code: AtomErrorCode::Cancelled,
                message: "session already has active input".to_string(),
            })
        })?;
        let (_tx, mut cancel_rx) = self.create_cancel_channel();
        let _cancel_guard = ActiveCancelGuard {
            slot: &self.active_cancels,
        };
        let mut closed_rx = self.closed_tx.subscribe();
        let dispatch = self.dispatch.execute(
            self.device.as_ref(),
            batch,
            (cancel_rx.clone(), closed_rx.clone()),
            current,
        );
        tokio::select! {
            biased;
            _ = crate::frame_wait::wait_cancelled(&mut cancel_rx, &mut closed_rx) => Err(ActionExecError::EmergencyStopped.into()),
            res = dispatch => res,
        }
    }

    pub(super) async fn stop_direct_input(&self) -> Result<(), DeviceNodeError> {
        self.dispatch.stop(self.device.as_ref()).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, routing::post};
    use futures_util::FutureExt;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn dropped_remote_dispatch_never_starts_a_queued_request() {
        let hits = Arc::new(AtomicUsize::new(0));
        let writes = hits.clone();
        let app = Router::new()
            .route(
                "/node/v1/sessions",
                post(|| async { Json(json!({"node_session_id":"s"})) }),
            )
            .route(
                "/node/v1/sessions/s/atoms",
                post(move || {
                    writes.fetch_add(1, Ordering::SeqCst);
                    async { Json(json!({"receipts":[]})) }
                }),
            )
            .route(
                "/node/v1/sessions/s/stop",
                post(|| async { Json(json!({"stopped":true})) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let node = crate::RemoteDeviceNode::connect(
            &url,
            &omni_cua_protocol::DeviceEndpoint::LocalDesktop,
        )
        .await
        .unwrap();
        let driver = Dispatch {
            input_allowed: Some(Arc::new(|| true)),
            ..Default::default()
        };
        let (signal, cancel) = watch::channel(false);
        let ops = vec![AtomOp::KeyDown {
            key: omni_cua_protocol::KeyCode::Shift,
        }];
        // Urgent steering drops the batch, but leaves the session live.
        assert!(
            driver
                .execute(&node, ops, (cancel, signal.subscribe()), || true)
                .now_or_never()
                .is_none()
        );
        driver.stop(&node).await.unwrap();
        assert!(!*signal.borrow());
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        server.abort();
    }
}

#[cfg(test)]
mod release_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Default)]
    struct Interrupted {
        held: AtomicBool,
        peer_stopping: AtomicBool,
    }

    #[async_trait::async_trait]
    impl DeviceNode for Interrupted {
        async fn scan(&self, _: ScanRequest) -> Result<ScanResult, DeviceNodeError> {
            panic!("scan not requested")
        }
        async fn subscribe_frames(
            &self,
            _: omni_cua_protocol::StreamConfig,
        ) -> Result<FrameReceiver, DeviceNodeError> {
            panic!("capture not requested")
        }
        async fn execute_atoms(&self, _: Vec<AtomOp>) -> Result<Vec<AtomReceipt>, DeviceNodeError> {
            struct PeerCleanup<'a>(&'a AtomicBool);
            impl Drop for PeerCleanup<'_> {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::SeqCst);
                }
            }
            self.held.store(true, Ordering::SeqCst);
            self.peer_stopping.store(true, Ordering::SeqCst);
            let _peer = PeerCleanup(&self.peer_stopping);
            tokio::task::yield_now().await;
            panic!("batch resumed during a conflicting release")
        }
        async fn emergency_stop(&self) -> Result<(), DeviceNodeError> {
            self.held.store(false, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn cancelled_batch_releases_even_if_peer_is_already_clean_on_drop() {
        let device = Arc::new(Interrupted::default());
        let peer = device.clone();
        let dispatch = Dispatch {
            input_allowed: Some(Arc::new(move || !peer.peer_stopping.load(Ordering::SeqCst))),
            ..Default::default()
        };
        let (tx, rx) = watch::channel(false);
        let ops = vec![AtomOp::KeyDown {
            key: omni_cua_protocol::KeyCode::Shift,
        }];
        let result = dispatch
            .execute(device.as_ref(), ops, (rx, tx.subscribe()), || true)
            .await;
        assert_eq!(result, Err(ActionExecError::EmergencyStopped.into()));
        assert!(!device.peer_stopping.load(Ordering::SeqCst));
        assert!(!device.held.load(Ordering::SeqCst));
    }
}
