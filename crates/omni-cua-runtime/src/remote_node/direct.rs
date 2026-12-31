//! Tag each direct batch with a session-local sequence. Dropping the HTTP
//! client future does not withdraw the request at the device. Keep ownership
//! through dispatch. A lost reply or a proxy error cannot prove completion.
use super::*;
use std::sync::atomic::AtomicU8;
use tokio::sync::RwLock;

// Concurrent failures accumulate the strongest outstanding obligation.
const CLEAR: u8 = 0;
const LOST_READ: u8 = 1;
const LOST_WRITE: u8 = 2;

#[derive(Default)]
pub(super) struct Pending {
    writes: RwLock<()>,
    retired: tokio::sync::watch::Sender<u64>,
    serial: Mutex<u64>,
    loss: AtomicU8,
    overdue: AtomicBool,
    exposed: AtomicBool,
    retired_session: AtomicBool,
}

impl Pending {
    // Reserve 1 for a stop before the first batch, including late retries.
    fn next_serial(&self) -> Option<u64> {
        let mut serial = self.serial.lock().ok()?;
        *serial = (*serial).max(1).checked_add(1)?;
        Some(*serial)
    }
}

fn uncertain() -> DeviceNodeError {
    DeviceNodeError::Disconnected {
        code: AtomErrorCode::DeviceDisconnected,
        message: "unconfirmed remote input; reconnect the device".into(),
    }
}

impl RemoteDeviceNode {
    pub(super) async fn send_direct(
        &self,
        req: reqwest::RequestBuilder,
        atoms: Vec<AtomOp>,
    ) -> Result<Vec<AtomReceipt>, DeviceNodeError> {
        let loss = if atoms.iter().all(|atom| {
            matches!(
                atom,
                AtomOp::Sleep { .. }
                    | AtomOp::ScanApps { .. }
                    | AtomOp::ScanDevice
                    | AtomOp::ClipboardGet
            )
        }) {
            LOST_READ
        } else {
            LOST_WRITE
        };
        let fence = self.direct.clone();
        let may_hold = atoms
            .iter()
            .any(|atom| matches!(atom, AtomOp::KeyDown { .. } | AtomOp::PointerDown { .. }));
        let seals = self.seals_on_delete;
        let allowed = crate::session_brain::direct::remote_admission();
        let client = self.client.clone();
        let token = self.auth_token.clone();
        let url = self.session_url("/stop");
        let (mut tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            // The receiver belongs to precisely one batch. Preemption, a
            // deadline or a lost frame stream can drop it without ending
            // the session. Never turn such a queued batch into a write.
            let Ok(_pending) = fence.writes.try_read() else {
                let _ = tx.send(Err(ActionExecError::EmergencyStopped.into()));
                return;
            };
            // Allocate before rechecking admission: a concurrent stop either
            // includes this sequence or prevents it from being dispatched.
            let Some(serial) = fence.next_serial() else {
                let _ = tx.send(Err(uncertain()));
                return;
            };
            if fence.loss.load(Ordering::Acquire) != CLEAR
                || fence.retired_session.load(Ordering::Acquire)
                || *fence.retired.borrow() >= serial
                || !allowed()
                || tx.is_closed()
            {
                let _ = tx.send(Err(ActionExecError::EmergencyStopped.into()));
                return;
            }
            if may_hold {
                fence.exposed.store(true, Ordering::Release);
            }
            let mut retirement = fence.retired.subscribe();
            let stop = || Self::stop_ack(client.post(&url), Some(serial), token.as_deref());
            let request = Self::read_atoms_redacted(
                req.header("omni-direct-input", serial),
                token.as_deref(),
            );
            tokio::pin!(request);
            // The write, not the stop RPC, owns compensation. An old node
            // can still press after the caller has received a timeout or
            // a failed stop. Keep the read permit until the final flush.
            let cancelled = async {
                tokio::select! {
                    _ = tx.closed() => (),
                    _ = retirement.wait_for(|last| *last >= serial) => (),
                }
            };
            let response = tokio::select! {
                res = &mut request => res,
                _ = cancelled => loop {
                    tokio::select! {
                        res = &mut request => break res,
                        _ = tokio::time::sleep(Duration::from_millis(12)) => {}
                    }
                    if matches!(stop().await, Ok(true)) {
                        break request.await;
                    }
                },
            };
            // Never hand off the device on headers alone. The write guard
            // spans body decoding and proof of each corresponding action.
            let response = response.and_then(|receipts| {
                crate::completion::valid_receipts(&atoms, &receipts)
                    .then_some(receipts)
                    .ok_or_else(uncertain)
            });
            let lost = response.is_err();
            if lost {
                fence.loss.fetch_max(loss, Ordering::AcqRel);
            }
            let detached = tx.send(response).is_err();
            if lost && loss == LOST_WRITE && !seals {
                // Own the same read guard through compensation. A generic
                // stop can release a late key but cannot rule out another.
                let compensate = async {
                    while !matches!(stop().await, Ok(true)) {
                        tokio::time::sleep(Duration::from_millis(32)).await;
                    }
                };
                if tokio::time::timeout(ATOMS_TIMEOUT, compensate)
                    .await
                    .is_err()
                {
                    fence.overdue.store(true, Ordering::Release);
                }
            } else if detached {
                let _ = stop().await;
            }
        });
        rx.await.map_err(|_| uncertain())?
    }

    pub(super) async fn request_stop(
        &self,
        generation: Option<&str>,
        retire: Option<u64>,
    ) -> Result<bool, DeviceNodeError> {
        let mut req = self.client.post(self.session_url("/stop"));
        if let Some(generation) = generation {
            req = req.header("omni-generation", generation);
        }
        Self::stop_ack(req, retire, self.auth_token.as_deref()).await
    }

    async fn stop_ack(
        mut req: reqwest::RequestBuilder,
        retire: Option<u64>,
        token: Option<&str>,
    ) -> Result<bool, DeviceNodeError> {
        if let Some(serial) = retire {
            req = req.header("omni-direct-retire", serial);
        }
        let resp = req
            .timeout(STOP_TIMEOUT)
            .send()
            .await
            .map_err(|err| auth::disconnected_err_redacted("emergency_stop", &err, token))?;

        let status = resp.status();
        if !status.is_success() {
            return Err(auth::parse_node_error_redacted(status, resp, token).await);
        }
        let proof = retire.is_some_and(|id| {
            resp.headers()
                .get("omni-direct-retired")
                .and_then(|v| v.to_str().ok())
                .and_then(|n| n.parse::<u64>().ok())
                == Some(id)
        });
        let ack = resp.json::<serde_json::Value>().await.map_err(|err| {
            auth::disconnected_err_redacted("emergency_stop acknowledgment", &err, token)
        })?;
        if ack["stopped"] != true {
            return Err(DeviceNodeError::Disconnected {
                code: AtomErrorCode::DeviceDisconnected,
                message: "remote emergency_stop was not acknowledged".into(),
            });
        }
        Ok(proof)
    }

    async fn retire_inputs(&self, fence: &Pending) -> Result<bool, DeviceNodeError> {
        let serial = (*fence.serial.lock().map_err(|_| uncertain())?).max(1);
        fence
            .retired
            .send_modify(|last| *last = (*last).max(serial));
        self.request_stop(None, Some(serial)).await
    }

    fn delete_session(&self) -> impl Future<Output = Result<(), DeviceNodeError>> + Send + 'static {
        let request = self
            .client
            .delete(self.session_url(""))
            .timeout(STOP_TIMEOUT);
        let id = self.node_session_id.clone();
        async move {
            let response = request
                .send()
                .await
                .and_then(reqwest::Response::error_for_status)
                .map_err(|_| uncertain())?;
            let ack = response
                .json::<serde_json::Value>()
                .await
                .map_err(|_| uncertain())?;
            if ack["deleted"] != true || ack["node_session_id"] != id {
                return Err(uncertain());
            }
            Ok(())
        }
    }

    // Closing and Drop share the same retirement order. Only a node that
    // can synchronously revoke pending input may unlink a live batch.
    pub(super) fn close_direct(
        &self,
    ) -> impl Future<Output = Result<(), DeviceNodeError>> + Send + 'static {
        let fence = self.direct.clone();
        fence.retired.send_replace(u64::MAX);
        let seals = self.seals_on_delete;
        let delete = self.delete_session();
        let stop = self.client.post(self.session_url("/stop"));
        let token = self.auth_token.clone();
        async move {
            if fence.retired_session.load(Ordering::Acquire) {
                return Ok(());
            }
            if seals {
                let (_drained, ack) = tokio::join!(fence.writes.write(), delete);
                if fence.exposed.load(Ordering::Acquire)
                    || fence.loss.load(Ordering::Acquire) == LOST_WRITE
                {
                    ack?;
                }
            } else {
                let _drained = fence.writes.write().await;
                if fence.overdue.load(Ordering::Acquire) {
                    // Preserve the last stop route on an unresolved node.
                    return Err(uncertain());
                }
                // Even a successful input reply may leave a key held. Don't
                // unlink a legacy route until release has been acknowledged.
                if fence.exposed.load(Ordering::Acquire) {
                    let serial = *fence.serial.lock().map_err(|_| uncertain())?;
                    Self::stop_ack(stop, Some(serial), token.as_deref()).await?;
                }
                let _ = delete.await;
            }
            Ok(())
        }
    }

    pub(super) async fn stop_direct(&self, fence: &Pending) -> Result<(), DeviceNodeError> {
        if fence.retired_session.load(Ordering::Acquire) {
            return Ok(());
        }
        // Interrupt first. Bound this caller's wait, never the writer's
        // obligation to compensate a delayed input.
        let _exclusive = if let Ok(idle) = fence.writes.try_write() {
            idle
        } else {
            if !self.retire_inputs(fence).await? && fence.loss.load(Ordering::Acquire) == LOST_WRITE
            {
                return Err(uncertain());
            }
            tokio::time::timeout(Duration::from_secs(3), fence.writes.write())
                .await
                .map_err(|_| uncertain())?
        };
        let proof = self.retire_inputs(fence).await?;
        fence.exposed.store(false, Ordering::Release);
        match fence.loss.load(Ordering::Acquire) {
            CLEAR => Ok(()),
            _ if proof => {
                fence.overdue.store(false, Ordering::Release);
                fence.loss.store(CLEAR, Ordering::Release);
                Ok(())
            }
            LOST_READ
                if crate::session_brain::direct::DELETING
                    .try_with(|v| *v)
                    .unwrap_or(false) =>
            {
                self.delete_session().await?;
                fence.retired_session.store(true, Ordering::Release);
                Ok(())
            }
            _ => Err(uncertain()),
        }
    }
}
