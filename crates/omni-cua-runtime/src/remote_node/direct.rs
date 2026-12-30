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
        atoms: &[AtomOp],
    ) -> Result<reqwest::Response, DeviceNodeError> {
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
        let allowed = crate::session_brain::direct::remote_admission();
        let client = self.client.clone();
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
            let mut retirement = fence.retired.subscribe();
            let stop = || Self::stop_ack(client.post(&url), Some(serial));
            let request = req.header("omni-direct-input", serial).send();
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
            // A gateway can respond before the device has finished. Publish
            // the loss while we still own this batch's read guard.
            if !response
                .as_ref()
                .is_ok_and(|r| r.status() == reqwest::StatusCode::OK)
            {
                fence.loss.fetch_max(loss, Ordering::AcqRel);
            }
            let response = response.map_err(|err| disconnected_err("execute_atoms", &err));
            if tx.send(response).is_err() {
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
        Self::stop_ack(req, retire).await
    }

    async fn stop_ack(
        mut req: reqwest::RequestBuilder,
        retire: Option<u64>,
    ) -> Result<bool, DeviceNodeError> {
        if let Some(serial) = retire {
            req = req.header("omni-direct-retire", serial);
        }
        let resp = req
            .timeout(STOP_TIMEOUT)
            .send()
            .await
            .map_err(|err| disconnected_err("emergency_stop", &err))?;

        let status = resp.status();
        if !status.is_success() {
            return Err(parse_node_error(status, resp).await);
        }
        let proof = retire.is_some_and(|id| {
            resp.headers()
                .get("omni-direct-retired")
                .and_then(|v| v.to_str().ok())
                .and_then(|n| n.parse::<u64>().ok())
                == Some(id)
        });
        let ack = resp
            .json::<serde_json::Value>()
            .await
            .map_err(|err| disconnected_err("emergency_stop acknowledgment", &err))?;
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

    // Explicit deletion can retire a lost read after a generic stop.
    // It cannot establish that an old physical write has been revoked.
    async fn retire_session(&self, fence: &Pending) -> Result<(), DeviceNodeError> {
        let response = self
            .client
            .delete(self.session_url(""))
            .timeout(STOP_TIMEOUT)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|_| uncertain())?;
        let ack = response
            .json::<serde_json::Value>()
            .await
            .map_err(|_| uncertain())?;
        if ack["deleted"] != true || ack["node_session_id"] != self.node_session_id {
            return Err(uncertain());
        }
        fence.retired_session.store(true, Ordering::Release);
        Ok(())
    }

    // Both shutdown and Drop seal admission before handing off cleanup.
    // DELETE may interrupt a suspended call only on a node that explicitly
    // supports revocation. A legacy node would unlink the last stop route.
    pub(super) fn close_direct(&self) -> impl Future<Output = ()> + Send + 'static {
        let fence = self.direct.clone();
        fence.retired.send_replace(u64::MAX);
        let seals = self.seals_on_delete;
        let delete = self
            .client
            .delete(self.session_url(""))
            .timeout(STOP_TIMEOUT);
        async move {
            if fence.retired_session.load(Ordering::Acquire) {
                return;
            }
            let drain = fence.writes.write();
            if seals {
                let _ = tokio::join!(drain, delete.send());
            } else {
                let _drained = drain.await;
                let _ = delete.send().await;
            }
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
            self.retire_inputs(fence).await?;
            tokio::time::timeout(Duration::from_secs(3), fence.writes.write())
                .await
                .map_err(|_| uncertain())?
        };
        let proof = self.retire_inputs(fence).await?;
        match fence.loss.load(Ordering::Acquire) {
            CLEAR => Ok(()),
            _ if proof => {
                fence.loss.store(CLEAR, Ordering::Release);
                Ok(())
            }
            LOST_READ
                if crate::session_brain::direct::DELETING
                    .try_with(|v| *v)
                    .unwrap_or(false) =>
            {
                self.retire_session(fence).await
            }
            _ => Err(uncertain()),
        }
    }
}
