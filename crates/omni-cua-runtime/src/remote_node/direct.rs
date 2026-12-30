//! Tag each direct batch with a session-local sequence. Dropping the HTTP
//! client future does not withdraw the request at the device. Keep ownership
//! until response headers (the server has finished the batch), not through
//! potentially large body decoding.
use super::*;
use tokio::sync::RwLock;

#[derive(Default)]
pub(super) struct Pending {
    writes: RwLock<()>,
    serial: std::sync::atomic::AtomicU64,
    unknown: AtomicBool,
    pub(super) retired_session: AtomicBool,
}

impl Pending {
    // Sequence numbers must not wrap into a previously retired range.
    fn next_serial(&self) -> Option<u64> {
        let mut current = self.serial.load(Ordering::SeqCst);
        loop {
            let next = current.checked_add(1)?;
            match self.serial.compare_exchange_weak(
                current,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return Some(next),
                Err(actual) => current = actual,
            }
        }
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
    ) -> Result<reqwest::Response, DeviceNodeError> {
        let fence = self.direct.clone();
        let allowed = crate::session_brain::direct::remote_admission();
        let stop = self
            .client
            .post(self.session_url("/stop"))
            .timeout(STOP_TIMEOUT);
        let (tx, rx) = tokio::sync::oneshot::channel();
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
            if fence.unknown.load(Ordering::Acquire)
                || fence.retired_session.load(Ordering::Acquire)
                || !allowed()
                || tx.is_closed()
            {
                let _ = tx.send(Err(ActionExecError::EmergencyStopped.into()));
                return;
            }
            let response = req
                .header("omni-direct-input", serial)
                .send()
                .await
                .map_err(|err| {
                    fence.unknown.store(true, Ordering::Release);
                    disconnected_err("execute_atoms", &err)
                });
            // The owner can disappear on disconnect or timeout. Release any
            // late down even if no caller remains to join the stop.
            if tx.send(response).is_err() {
                let _ = stop.header("omni-direct-retire", serial).send().await;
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
        let serial = fence.serial.load(Ordering::SeqCst);
        self.request_stop(None, (serial != 0).then_some(serial))
            .await
    }

    // A legacy node cannot prove a retirement. Only an explicit user
    // deletion with both a stop and a matching close acknowledgement can
    // release an uncertain connection in that case.
    async fn retire_session(&self, fence: &Pending) -> Result<(), DeviceNodeError> {
        let response = self
            .client
            .delete(self.session_url(""))
            .timeout(STOP_TIMEOUT)
            .send()
            .await
            .map_err(|_| uncertain())?;
        if !response.status().is_success() {
            return Err(uncertain());
        }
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

    pub(super) async fn stop_direct(&self, fence: &Pending) -> Result<(), DeviceNodeError> {
        if fence.retired_session.load(Ordering::Acquire) {
            return Ok(());
        }
        // Never wait for a request to complete before interrupting it.
        // Legacy peers lack a watermark. Compensate while the original
        // request is still in flight as well as after its final response.
        let _exclusive = if let Ok(idle) = fence.writes.try_write() {
            idle
        } else {
            tokio::time::timeout(Duration::from_secs(3), async {
                let drain = fence.writes.write();
                tokio::pin!(drain);
                loop {
                    if self.retire_inputs(fence).await? {
                        return Ok::<_, DeviceNodeError>(drain.await);
                    }
                    tokio::select! {
                        lock = &mut drain => return Ok(lock),
                        _ = tokio::time::sleep(Duration::from_millis(12)) => {}
                    }
                }
            })
            .await
            .map_err(|_| uncertain())??
        };
        let proof = self.retire_inputs(fence).await?;
        if fence.unknown.load(Ordering::Acquire) {
            if proof {
                fence.unknown.store(false, Ordering::Release);
            } else if crate::session_brain::direct::DELETING
                .try_with(|v| *v)
                .unwrap_or(false)
            {
                self.retire_session(fence).await?;
            } else {
                return Err(uncertain());
            }
        }
        Ok(())
    }
}
