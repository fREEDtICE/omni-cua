//! macOS resident hardware video capture (`ScreenCaptureKit`, `docs/01` §5).

#[cfg(target_os = "macos")]
mod ffi;

#[cfg(target_os = "macos")]
pub use ffi::MacosScreenCapture;
