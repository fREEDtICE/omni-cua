use crate::active_state::{ActionDriver, ActionExecError};
use crate::coord_mapper::{CoordMapError, CoordMapper};
use crate::macos::ffi;
use crate::macos::keymap::{compute_modifier_flags, keycode_to_macos, modifier_flag_for_key};
use crate::macos::parse::{
    ClickStateTracker, post_text_input_scalars, validate_bundle_id, validate_open_url,
};
use crate::macos::scanner::MacosSystemScanner;
use crate::scanner::SystemScanner;
use async_trait::async_trait;
use omni_cua_protocol::{
    AtomErrorCode, AtomOp, DisplayInfo, KeyCode, NormalizedCoord, OpenTarget, PointerButton,
    ScanRequest,
};
use std::collections::BTreeSet;
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

const SUBPROCESS_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Default)]
struct MacosInputState {
    last_logical_pos: Option<(f64, f64)>,
    held_buttons: BTreeSet<PointerButton>,
    held_keys: BTreeSet<KeyCode>,
    click_state: ClickStateTracker,
}

/// Native macOS 13-primitive `ActionDriver` (`docs/01-architecture-design.md` §4.2 & §5).
///
/// Strictly implements only the 13 orthogonal `AtomOp` primitives (composite macros stay in
/// `AtomComposer`). Converts normalized `[0.0, 1.0]` coordinates to 1x logical points via
/// `CoordMapper`, tracks held buttons/modifiers for drag & shortcut fidelity, and honestly
/// reports `AtomErrorCode::PermissionDenied` when macOS Accessibility permission is absent.
#[derive(Debug)]
pub struct MacosActionDriver {
    mapper: Mutex<CoordMapper>,
    input_state: Mutex<MacosInputState>,
    scanner: MacosSystemScanner,
}

impl MacosActionDriver {
    /// Creates a macOS driver targeting a specific display geometry (supports primary Retina 2x
    /// as well as negative-origin secondary monitors).
    pub fn new(display: DisplayInfo) -> Result<Self, CoordMapError> {
        let mapper = CoordMapper::new(display)?;
        Ok(Self {
            mapper: Mutex::new(mapper),
            input_state: Mutex::new(MacosInputState::default()),
            scanner: MacosSystemScanner::new(),
        })
    }

    /// Atomically hot-switches the coordinate mapper to a new active display and clears the
    /// cached pointer location so subsequent clicks never reuse coordinates from the previous display.
    pub fn set_display(&self, display: DisplayInfo) -> Result<(), CoordMapError> {
        let new_mapper = CoordMapper::new(display)?;
        *self.lock_mapper() = new_mapper;
        self.lock_state().last_logical_pos = None;
        Ok(())
    }

    /// Returns the display geometry currently targeted by this driver's `CoordMapper`.
    pub fn active_display(&self) -> DisplayInfo {
        self.lock_mapper().display().clone()
    }

    /// Queries macOS Accessibility permission status (`AXIsProcessTrusted()`).
    pub fn is_accessibility_trusted() -> bool {
        ffi::is_accessibility_trusted()
    }

    fn require_accessibility() -> Result<(), ActionExecError> {
        if !ffi::is_accessibility_trusted() {
            return Err(ActionExecError::Driver {
                code: AtomErrorCode::PermissionDenied,
                message: "macOS Accessibility permission is required \
                          (System Settings -> Privacy & Security -> Accessibility)"
                    .to_string(),
            });
        }
        Ok(())
    }

    fn lock_mapper(&self) -> std::sync::MutexGuard<'_, CoordMapper> {
        match self.mapper.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, MacosInputState> {
        match self.input_state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn map_normalized(&self, x: f32, y: f32) -> Result<(f64, f64), ActionExecError> {
        let nx = NormalizedCoord::new(x).map_err(|_| ActionExecError::Driver {
            code: AtomErrorCode::InvalidCoordinate,
            message: format!("pointer x={x} must be finite and within [0.0, 1.0]"),
        })?;
        let ny = NormalizedCoord::new(y).map_err(|_| ActionExecError::Driver {
            code: AtomErrorCode::InvalidCoordinate,
            message: format!("pointer y={y} must be finite and within [0.0, 1.0]"),
        })?;
        let mapper = self.lock_mapper();
        Ok(mapper.to_logical_point(nx, ny))
    }

    fn ensure_desktop_pointer(pointer_id: u8) -> Result<(), ActionExecError> {
        if pointer_id != 0 {
            return Err(ActionExecError::Driver {
                code: AtomErrorCode::UnsupportedOnPlatform,
                message: format!(
                    "multi-touch pointer_id={pointer_id} is not supported on macOS desktop"
                ),
            });
        }
        Ok(())
    }

    fn handle_pointer_move(
        &self,
        x: f32,
        y: f32,
        pointer_id: u8,
    ) -> Result<Option<String>, ActionExecError> {
        Self::ensure_desktop_pointer(pointer_id)?;
        let (lx, ly) = self.map_normalized(x, y)?;
        Self::require_accessibility()?;

        // Single synchronous lock scope across OS HID post + state update (zero `.await`,
        // linearizable with concurrent `emergency_stop()` cleanup tasks).
        let mut st = self.lock_state();
        let held_button = st.held_buttons.iter().next().copied();
        let flags = compute_modifier_flags(&st.held_keys, false);
        ffi::post_pointer_move(lx, ly, held_button, flags)?;
        st.last_logical_pos = Some((lx, ly));
        Ok(None)
    }

    fn validate_button(button: PointerButton, pointer_id: u8) -> Result<(), ActionExecError> {
        Self::ensure_desktop_pointer(pointer_id)?;
        if button == PointerButton::Touch {
            return Err(ActionExecError::Driver {
                code: AtomErrorCode::UnsupportedOnPlatform,
                message: "PointerButton::Touch is not supported on macOS desktop".to_string(),
            });
        }
        Ok(())
    }

    /// Pure capability check for one input atom. Returns whether input permission is required.
    fn validate_input_op(op: &AtomOp) -> Result<bool, ActionExecError> {
        match op {
            AtomOp::PointerDown { button, pointer_id }
            | AtomOp::PointerUp { button, pointer_id } => {
                Self::validate_button(*button, *pointer_id)?;
                Ok(true)
            }
            AtomOp::KeyDown { key } | AtomOp::KeyUp { key } => {
                keycode_to_macos(key)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn handle_pointer_button(
        &self,
        button: PointerButton,
        pointer_id: u8,
        is_down: bool,
    ) -> Result<Option<String>, ActionExecError> {
        Self::validate_button(button, pointer_id)?;
        Self::require_accessibility()?;

        let mut st = self.lock_state();
        let (lx, ly) = match st.last_logical_pos {
            Some(pt) => pt,
            None => ffi::current_cursor_location()?,
        };
        let flags = compute_modifier_flags(&st.held_keys, false);
        let click_count =
            st.click_state
                .next_click_state(button, (lx, ly), is_down, Instant::now());
        ffi::post_mouse_button(lx, ly, button, is_down, flags, click_count)?;
        st.last_logical_pos = Some((lx, ly));
        if is_down {
            st.held_buttons.insert(button);
        } else {
            st.held_buttons.remove(&button);
        }
        Ok(None)
    }

    fn handle_key(&self, key: &KeyCode, is_down: bool) -> Result<Option<String>, ActionExecError> {
        let mapping = keycode_to_macos(key)?;
        Self::require_accessibility()?;

        let mut st = self.lock_state();
        let mut flags = compute_modifier_flags(
            st.held_keys.iter().filter(|k| is_down || *k != key),
            mapping.needs_shift,
        );
        if is_down {
            flags |= modifier_flag_for_key(key);
        }
        ffi::post_key(mapping.keycode, is_down, flags)?;
        if is_down {
            st.held_keys.insert(key.clone());
        } else {
            st.held_keys.remove(key);
        }
        Ok(None)
    }

    async fn handle_text_input(text: &str) -> Result<Option<String>, ActionExecError> {
        if text.is_empty() {
            return Ok(None);
        }
        Self::require_accessibility()?;
        post_text_input_scalars(text, ffi::post_unicode_chunk).await?;
        Ok(None)
    }

    async fn handle_clipboard_set(text: &str) -> Result<Option<String>, ActionExecError> {
        let mut child = Command::new("/usr/bin/pbcopy")
            .env("LANG", "en_US.UTF-8")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|err| ActionExecError::Driver {
                code: AtomErrorCode::InternalError,
                message: format!("failed spawning pbcopy: {err}"),
            })?;

        let mut stdin = child.stdin.take();
        let output = tokio::time::timeout(SUBPROCESS_TIMEOUT, async {
            if let Some(mut writer) = stdin.take() {
                writer
                    .write_all(text.as_bytes())
                    .await
                    .map_err(|err| ActionExecError::Driver {
                        code: AtomErrorCode::InternalError,
                        message: format!("failed writing to pbcopy stdin: {err}"),
                    })?;
                drop(writer);
            }
            child
                .wait_with_output()
                .await
                .map_err(|err| ActionExecError::Driver {
                    code: AtomErrorCode::InternalError,
                    message: format!("pbcopy wait failed: {err}"),
                })
        })
        .await
        .map_err(|_| ActionExecError::Driver {
            code: AtomErrorCode::InternalError,
            message: "pbcopy timed out".to_string(),
        })??;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(ActionExecError::Driver {
                code: AtomErrorCode::InternalError,
                message: format!("pbcopy failed ({}): {}", output.status, stderr.trim()),
            });
        }
        Ok(None)
    }

    async fn handle_clipboard_get() -> Result<Option<String>, ActionExecError> {
        let child = Command::new("/usr/bin/pbpaste")
            .env("LANG", "en_US.UTF-8")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|err| ActionExecError::Driver {
                code: AtomErrorCode::InternalError,
                message: format!("failed spawning pbpaste: {err}"),
            })?;
        let output = tokio::time::timeout(SUBPROCESS_TIMEOUT, child.wait_with_output())
            .await
            .map_err(|_| ActionExecError::Driver {
                code: AtomErrorCode::InternalError,
                message: "pbpaste timed out".to_string(),
            })?
            .map_err(|err| ActionExecError::Driver {
                code: AtomErrorCode::InternalError,
                message: format!("pbpaste wait failed: {err}"),
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(ActionExecError::Driver {
                code: AtomErrorCode::InternalError,
                message: format!("pbpaste failed ({}): {}", output.status, stderr.trim()),
            });
        }
        let text = String::from_utf8(output.stdout).map_err(|err| ActionExecError::Driver {
            code: AtomErrorCode::InternalError,
            message: format!("clipboard contains non-UTF-8 bytes: {err}"),
        })?;
        Ok(Some(text))
    }

    async fn handle_os_open(target: &OpenTarget) -> Result<Option<String>, ActionExecError> {
        let mut cmd = Command::new("/usr/bin/open");
        cmd.env("LC_ALL", "C");
        match target {
            OpenTarget::AppId(bundle_id) => {
                let id = validate_bundle_id(bundle_id)?;
                cmd.args(["-b", id]);
            }
            OpenTarget::Url(url) => {
                let valid = validate_open_url(url)?;
                cmd.arg(valid);
            }
        }
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|err| ActionExecError::Driver {
                code: AtomErrorCode::InternalError,
                message: format!("failed spawning /usr/bin/open: {err}"),
            })?;
        let output = tokio::time::timeout(SUBPROCESS_TIMEOUT, child.wait_with_output())
            .await
            .map_err(|_| ActionExecError::Driver {
                code: AtomErrorCode::InternalError,
                message: "/usr/bin/open timed out".to_string(),
            })?
            .map_err(|err| ActionExecError::Driver {
                code: AtomErrorCode::InternalError,
                message: format!("/usr/bin/open wait failed: {err}"),
            })?;
        if output.status.success() {
            return Ok(None);
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let lower = stderr.to_ascii_lowercase();
        let code = if matches!(target, OpenTarget::AppId(_))
            && (lower.contains("lscopyapplicationurlsforbundleidentifier")
                || lower.contains("unable to find application")
                || lower.contains("not found")
                || lower.contains("cannot find")
                || lower.contains("-10814"))
        {
            AtomErrorCode::AppNotFound
        } else {
            AtomErrorCode::InternalError
        };
        Err(ActionExecError::Driver {
            code,
            message: if stderr.is_empty() {
                format!("/usr/bin/open exited with {}", output.status)
            } else {
                stderr
            },
        })
    }
}

#[async_trait]
impl ActionDriver for MacosActionDriver {
    fn validate_down(&self, op: &AtomOp) -> Result<(), ActionExecError> {
        if matches!(op, AtomOp::PointerDown { .. } | AtomOp::KeyDown { .. }) {
            Self::validate_input_op(op)?;
            Self::require_accessibility()?;
        }
        Ok(())
    }

    fn validate_batch(&self, batch: &[AtomOp]) -> Result<(), ActionExecError> {
        let mut needs_accessibility = false;
        for op in batch {
            needs_accessibility |= Self::validate_input_op(op)?;
        }
        if needs_accessibility {
            Self::require_accessibility()?;
        }
        Ok(())
    }

    async fn execute_atom(&self, op: &AtomOp) -> Result<Option<String>, ActionExecError> {
        match op {
            AtomOp::PointerMove { x, y, pointer_id } => {
                self.handle_pointer_move(*x, *y, *pointer_id)
            }
            AtomOp::PointerDown { button, pointer_id } => {
                self.handle_pointer_button(*button, *pointer_id, true)
            }
            AtomOp::PointerUp { button, pointer_id } => {
                self.handle_pointer_button(*button, *pointer_id, false)
            }
            AtomOp::Wheel { dx, dy } => {
                Self::require_accessibility()?;
                ffi::post_wheel(*dx, *dy)?;
                Ok(None)
            }
            AtomOp::KeyDown { key } => self.handle_key(key, true),
            AtomOp::KeyUp { key } => self.handle_key(key, false),
            AtomOp::TextInput { text } => Self::handle_text_input(text).await,
            AtomOp::ClipboardSet { text } => Self::handle_clipboard_set(text).await,
            AtomOp::ClipboardGet => Self::handle_clipboard_get().await,
            AtomOp::ScanDevice => {
                self.scanner
                    .scan(&ScanRequest {
                        include_installed_apps: false,
                        app_query: None,
                    })
                    .await
                    .map_err(|err| ActionExecError::Driver {
                        code: AtomErrorCode::InternalError,
                        message: err.to_string(),
                    })?;
                Ok(None)
            }
            AtomOp::ScanApps { query } => {
                self.scanner
                    .scan(&ScanRequest {
                        include_installed_apps: true,
                        app_query: query.clone(),
                    })
                    .await
                    .map_err(|err| ActionExecError::Driver {
                        code: AtomErrorCode::InternalError,
                        message: err.to_string(),
                    })?;
                Ok(None)
            }
            AtomOp::OsOpen { target } => Self::handle_os_open(target).await,
            AtomOp::Sleep { ms } => {
                tokio::time::sleep(Duration::from_millis(u64::from(*ms))).await;
                Ok(None)
            }
        }
    }
}
