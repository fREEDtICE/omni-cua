//! A direct batch can reach the node after its stop on a different connection.
//! The watermark belongs to one hosted session, not to a client connection.
use super::*;
use axum::http::HeaderMap;
use tokio::sync::RwLock;

pub(super) fn sequence(headers: &HeaderMap, key: &'static str) -> Result<Option<u64>, ()> {
    let mut fields = headers.get_all(key).iter();
    let Some(raw) = fields.next() else {
        return Ok(None);
    };
    let id = raw
        .to_str()
        .map_err(|_| ())?
        .parse::<u64>()
        .map_err(|_| ())?;
    if fields.next().is_some()
        || id == 0
        || headers.contains_key("omni-generation")
        || headers.contains_key("omni-operation")
    {
        return Err(());
    }
    Ok(Some(id))
}

pub(super) struct Direct {
    retired: watch::Sender<u64>,
    in_flight: RwLock<()>,
}

impl Default for Direct {
    fn default() -> Self {
        Self {
            retired: watch::channel(0).0,
            in_flight: RwLock::new(()),
        }
    }
}

impl Direct {
    pub(super) async fn run(
        &self,
        device: &dyn DeviceNode,
        id: u64,
        atoms: Vec<AtomOp>,
    ) -> Option<Result<Vec<omni_cua_protocol::AtomReceipt>, DeviceNodeError>> {
        let _batch = self.in_flight.try_read().ok()?;
        let mut retired = self.retired.subscribe();
        tokio::select! {
            biased;
            _ = retired.wait_for(|last| *last >= id) => None,
            result = device.execute_atoms(atoms) => Some(result),
        }
    }

    pub(super) async fn stop(
        &self,
        device: &dyn DeviceNode,
        id: u64,
    ) -> Result<(), DeviceNodeError> {
        self.retired.send_if_modified(|last| {
            if *last >= id {
                return false;
            }
            *last = id;
            true
        });
        // Interrupt before draining a poll that may be in a synchronous
        // driver call. Flush any late press before confirming retirement.
        let _exclusive = if let Ok(lock) = self.in_flight.try_write() {
            lock
        } else {
            device.emergency_stop().await?;
            self.in_flight.write().await
        };
        device.emergency_stop().await
    }
}
