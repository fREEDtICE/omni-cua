//! A raw /atoms request has no generation on the wire. Dropping the HTTP
//! client future does not withdraw the request at the device. Keep ownership
//! until response headers (the server has finished the batch), not through
//! potentially large body decoding.
use super::*;
use tokio::sync::RwLock;

#[derive(Default)]
pub(super) struct Pending {
    writes: RwLock<()>,
    unknown: AtomicBool,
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
            if fence.unknown.load(Ordering::Acquire) || !allowed() || tx.is_closed() {
                let _ = tx.send(Err(ActionExecError::EmergencyStopped.into()));
                return;
            }
            let response = req.send().await.map_err(|err| {
                fence.unknown.store(true, Ordering::Release);
                disconnected_err("execute_atoms", &err)
            });
            // The owner can disappear on disconnect or timeout. Release any
            // late down even if no caller remains to join the stop.
            if tx.send(response).is_err() {
                let _ = stop.send().await;
            }
        });
        rx.await.map_err(|_| uncertain())?
    }

    pub(super) async fn stop_direct(&self, fence: &Pending) -> Result<(), DeviceNodeError> {
        // Interrupt active inputs immediately. If an earlier request was
        // still crossing the network, fence new writes and stop again after
        // it settles. No positive acknowledgement on unknown outcomes.
        let _fence = if let Ok(idle) = fence.writes.try_write() {
            idle
        } else {
            self.send_stop(None).await?;
            tokio::time::timeout(Duration::from_secs(3), fence.writes.write())
                .await
                .map_err(|_| uncertain())?
        };
        self.send_stop(None).await?;
        if fence.unknown.load(Ordering::Acquire) {
            return Err(uncertain());
        }
        Ok(())
    }
}
