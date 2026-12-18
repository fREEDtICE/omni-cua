//! macOS platform-action implementation (`docs/01-architecture-design.md` §4 & §5).
//!
//! Pure parsing (`parse`) and keycode mapping (`keymap`) compile and run unit/property tests on
//! all 3 CI operating systems (Linux / macOS / Windows); OS FFI (`ffi`), `MacosSystemScanner`,
//! and `MacosActionDriver` compile exclusively on `target_os = "macos"`.

pub mod keymap;
pub mod parse;

#[cfg(target_os = "macos")]
pub mod driver;
#[cfg(target_os = "macos")]
mod ffi;
#[cfg(target_os = "macos")]
pub mod scanner;

#[cfg(target_os = "macos")]
pub use driver::MacosActionDriver;
#[cfg(target_os = "macos")]
pub use scanner::MacosSystemScanner;
