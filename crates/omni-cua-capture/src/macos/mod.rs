//! macOS resident hardware video capture (`ScreenCaptureKit`, `docs/01` §5).

#[cfg(target_os = "macos")]
mod ffi;

#[cfg(target_os = "macos")]
pub use ffi::MacosScreenCapture;

#[cfg(target_os = "macos")]
use crate::pipeline::CaptureError;
#[cfg(target_os = "macos")]
use omni_cua_protocol::StreamConfig;
#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "macos")]
use std::sync::{Condvar, Mutex, mpsc};

#[cfg(target_os = "macos")]
#[derive(Debug)]
pub(crate) enum CaptureCommand {
    SwitchDisplay(u32),
    UpdateConfig(StreamConfig),
}

#[cfg(target_os = "macos")]
#[derive(Debug)]
struct CaptureControlState {
    stopped: bool,
    pending_op: Option<(CaptureCommand, mpsc::SyncSender<Result<(), CaptureError>>)>,
}

#[cfg(target_os = "macos")]
#[derive(Debug)]
pub(crate) struct CaptureControl {
    state: Mutex<CaptureControlState>,
    cvar: Condvar,
}

#[cfg(target_os = "macos")]
impl CaptureControl {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(CaptureControlState {
                stopped: false,
                pending_op: None,
            }),
            cvar: Condvar::new(),
        }
    }

    pub(crate) fn request_stop(&self) {
        let mut st = match self.state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        st.stopped = true;
        // Dropping any pending reply sender immediately wakes waiting callers with Disconnected.
        let _ = st.pending_op.take();
        self.cvar.notify_all();
    }

    pub(crate) fn request_op(
        &self,
        cmd: CaptureCommand,
    ) -> Result<mpsc::Receiver<Result<(), CaptureError>>, CaptureError> {
        let mut st = match self.state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if st.stopped {
            return Err(CaptureError::Disconnected(
                "capture stream is already stopped".to_string(),
            ));
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel::<Result<(), CaptureError>>(1);
        st.pending_op = Some((cmd, reply_tx));
        self.cvar.notify_all();
        Ok(reply_rx)
    }

    pub(crate) fn wait_next_op(
        &self,
    ) -> Option<(CaptureCommand, mpsc::SyncSender<Result<(), CaptureError>>)> {
        let mut st = match self.state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        loop {
            if st.stopped {
                let _ = st.pending_op.take();
                return None;
            }
            if let Some(req) = st.pending_op.take() {
                return Some(req);
            }
            st = match self.cvar.wait(st) {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) struct SuppressFramesGuard<'a> {
    flag: &'a AtomicBool,
}

#[cfg(target_os = "macos")]
impl<'a> SuppressFramesGuard<'a> {
    pub(crate) fn new(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::SeqCst);
        Self { flag }
    }
}

#[cfg(target_os = "macos")]
impl Drop for SuppressFramesGuard<'_> {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::{CaptureCommand, CaptureControl};
    use crate::pipeline::CaptureError;
    use omni_cua_protocol::StreamConfig;
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::Duration;

    #[test]
    fn request_stop_drops_pending_update_config_and_wakes_caller() {
        let control = CaptureControl::new();
        let rx = control
            .request_op(CaptureCommand::UpdateConfig(StreamConfig {
                target_fps: 15,
                max_long_edge: 640,
                ..Default::default()
            }))
            .expect("enqueue update_config");
        control.request_stop();
        assert_eq!(
            rx.recv_timeout(Duration::from_millis(50)),
            Err(RecvTimeoutError::Disconnected)
        );
        assert!(matches!(
            control.request_op(CaptureCommand::SwitchDisplay(1)),
            Err(CaptureError::Disconnected(_))
        ));
        assert!(control.wait_next_op().is_none());
    }

    #[test]
    fn request_op_delivers_switch_and_config_commands() {
        let control = CaptureControl::new();
        let rx_cfg = control
            .request_op(CaptureCommand::UpdateConfig(StreamConfig {
                target_fps: 20,
                max_long_edge: 960,
                ..Default::default()
            }))
            .expect("enqueue config");
        let (cmd, reply) = control.wait_next_op().expect("pop config");
        assert!(matches!(
            cmd,
            CaptureCommand::UpdateConfig(StreamConfig {
                target_fps: 20,
                max_long_edge: 960,
                ..
            })
        ));
        reply.send(Ok(())).expect("send reply");
        assert_eq!(rx_cfg.recv_timeout(Duration::from_millis(50)), Ok(Ok(())));

        let rx_switch = control
            .request_op(CaptureCommand::SwitchDisplay(42))
            .expect("enqueue switch");
        let (cmd, reply) = control.wait_next_op().expect("pop switch");
        assert!(matches!(cmd, CaptureCommand::SwitchDisplay(42)));
        reply.send(Ok(())).expect("send switch reply");
        assert_eq!(
            rx_switch.recv_timeout(Duration::from_millis(50)),
            Ok(Ok(()))
        );
    }
}
