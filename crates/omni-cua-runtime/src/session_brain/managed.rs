use super::*;
use crate::runtime::{Administration, Control, Invocation, Session};

impl SessionBrain {
    pub fn with_role_models(mut self, path: &std::path::Path) -> Result<Self, &'static str> {
        self.managed = Some(Arc::new(Session::configured(self.device.clone(), path)?));
        Ok(self)
    }
    pub(crate) fn managed_session(&self) -> Option<&Session> {
        self.managed.as_deref()
    }
    pub fn administration(&self) -> Option<Administration<'_>> {
        self.managed.as_deref().map(Session::admin)
    }
    pub async fn resume(
        &self,
        run: &str,
        version: u64,
        disable: bool,
        tx: mpsc::Sender<SseEvent>,
        cancel: watch::Receiver<bool>,
    ) -> Result<(), &'static str> {
        let _slot = self.try_acquire_task_slot().ok_or("session busy")?;
        let session = self.managed.as_ref().ok_or("not configured")?;
        if *self.closed_tx.borrow() {
            return Err("closed session");
        }
        let snapshot = session.restore(run, version, disable)?;
        let mut request: TaskRequest = serde_json::from_value(serde_json::json!({"goal":"resume"}))
            .map_err(|_| "invalid task")?;
        let control = session.begin(&mut request, Some(snapshot), false);
        self.join_managed(_slot, request, control, tx, cancel).await;
        Ok(())
    }
    // Keep the task slot and the cancellation cleanup alive if an SDK caller
    // drops the run future. HTTP and MCP already own a per-run cancel sender.
    pub(super) async fn join_managed(
        &self,
        slot: OwnedMutexGuard<()>,
        request: TaskRequest,
        control: Control,
        sse: mpsc::Sender<SseEvent>,
        cancel: watch::Receiver<bool>,
    ) {
        struct StopOnDrop(Control);
        impl Drop for StopOnDrop {
            fn drop(&mut self) {
                self.0.stop()
            }
        }
        let _guard = StopOnDrop(control.clone());
        let _ = self
            .spawn_managed(slot, request, control, sse, cancel)
            .await;
    }

    pub(super) fn spawn_managed(
        &self,
        slot: OwnedMutexGuard<()>,
        request: TaskRequest,
        control: Control,
        sse: mpsc::Sender<SseEvent>,
        cancel: watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        let session = self.managed.clone();
        let session_id = self.session_id.clone();
        let deploy = self.deploy_mode;
        if *self.closed_tx.borrow() {
            control.stop()
        }
        tokio::spawn(async move {
            let _slot = slot;
            if let Some(session) = session {
                session
                    .execute(Invocation {
                        session_id: &session_id,
                        deploy,
                        request,
                        control,
                        sse,
                        cancel,
                    })
                    .await
            }
        })
    }
}

/// Preserve omitted v1 defaults on the v1 path. A role-bound task only
/// inherits limits explicitly provided by the caller.
#[derive(Debug, serde::Deserialize)]
#[serde(try_from = "serde_json::Value")]
pub(crate) struct Submission {
    pub task: TaskRequest,
    pub user_initiated: bool,
    pub timeout: Option<u64>,
    steps: Option<u32>,
}

#[derive(Default, Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Limits {
    pub timeout_ms: Option<std::num::NonZeroU64>,
}

impl TryFrom<serde_json::Value> for Submission {
    type Error = &'static str;
    fn try_from(raw: serde_json::Value) -> Result<Self, Self::Error> {
        let task: TaskRequest = serde_json::from_value(raw.clone()).map_err(|_| "invalid task")?;
        let limits = raw
            .get("limits")
            .map(|v| serde_json::from_value::<Limits>(v.clone()))
            .transpose()
            .map_err(|_| "invalid limits or unsupported hard cost cap")?
            .unwrap_or_default();
        let timeout = limits
            .timeout_ms
            .map(Into::into)
            .into_iter()
            .chain(
                raw.get("timeout_ms")
                    .map(|_| task.timeout_ms)
                    .filter(|ms| *ms != 0),
            )
            .min();
        let steps = raw.get("max_steps").map(|_| task.max_steps);
        Ok(Self {
            task,
            user_initiated: raw["user_initiated"].as_bool().unwrap_or(false),
            timeout,
            steps,
        })
    }
}

impl Submission {
    pub(super) fn managed(mut self) -> TaskRequest {
        self.task.timeout_ms = self.timeout.unwrap_or_default();
        self.task.max_steps = self.steps.unwrap_or_default();
        self.task
    }
}

impl SessionBrain {
    pub(crate) fn steer_request(
        &self,
        req: SteerRequest,
        timeout: Option<u64>,
    ) -> Result<SteerResponse, SteerError> {
        if let Some(session) = &self.managed {
            return session.steer(req, &self.session_id, timeout);
        }
        self.steer(req)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn zero_legacy_timeout_does_not_cancel_explicit_task_deadline() {
        let request = serde_json::from_value::<Submission>(
            serde_json::json!({"goal":"test","timeout_ms":0,"limits":{"timeout_ms":500}}),
        )
        .unwrap();
        assert_eq!(request.managed().timeout_ms, 500);
    }
}
