//! Zero-overhead compile-time fault injection macros for `omni-cua`.
//!
//! When built without `--features failpoints` (default Release builds),
//! `omni_fail_point!` compiles away completely (zero bytes, zero runtime cost).
//! When built with `--features failpoints`, tests can inject `return(...)`,
//! `panic`, `delay(ms)`, or `pause` at exact critical boundaries.

#[cfg(feature = "failpoints")]
pub use fail;

/// Trigger a named failpoint with an optional value handler.
///
/// Naming convention: `<layer>::<component>::<exact_boundary_point>`
#[cfg(feature = "failpoints")]
#[macro_export]
macro_rules! omni_fail_point {
    ($name:expr) => {
        $crate::fail::fail_point!($name);
    };
    ($name:expr, |$arg:ident| $body:expr) => {
        $crate::fail::fail_point!($name, |$arg| $body);
    };
}

#[cfg(not(feature = "failpoints"))]
#[macro_export]
macro_rules! omni_fail_point {
    ($name:expr) => {};
    ($name:expr, |$arg:ident| $body:expr) => {{
        let _ = || {
            let $arg: Option<String> = None;
            let _ = $arg;
        };
    }};
}

/// Evaluates a named failpoint and returns `Some(msg)` if injected with `return(...)`,
/// or `None` otherwise (compiles to a constant `None` when `failpoints` feature is off).
#[cfg(feature = "failpoints")]
#[macro_export]
macro_rules! omni_fail_point_return {
    ($name:expr, $default_msg:expr) => {
        (|| -> Option<String> {
            $crate::fail::fail_point!($name, |val| {
                Some(val.unwrap_or_else(|| $default_msg.to_string()))
            });
            None
        })()
    };
}

#[cfg(not(feature = "failpoints"))]
#[macro_export]
macro_rules! omni_fail_point_return {
    ($name:expr, $default_msg:expr) => {{
        let _ = ($name, $default_msg);
        Option::<String>::None
    }};
}

/// Returns `true` only when compiled with `--features failpoints`.
pub const fn failpoints_enabled() -> bool {
    cfg!(feature = "failpoints")
}
