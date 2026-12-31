//! Isolated macOS OS FFI boundary for `omni-cua-action` (`docs/03-engineering-harness.md` §2.1).
//!
//! This module is the ONLY place in `omni-cua-action` where `unsafe` is permitted, strictly
//! scoped to minimal ApplicationServices/CoreServices/CoreGraphics C calls (`AXIsProcessTrusted`,
//! `LSCopyDefaultHandlerForURLScheme`, and `CGWindowList` bounds extraction) with explicit
//! `// SAFETY:` proofs on every block.
#![allow(unsafe_code)]

use crate::active_state::ActionExecError;
use crate::macos::parse::{post_complete_key_pair, rotation_from_degrees};
use crate::scanner::ScanError;
use core_foundation::base::{CFType, TCFType};
use core_foundation::dictionary::CFDictionary;
use core_foundation::number::CFNumber;
use core_foundation::string::{CFString, CFStringRef};
use core_graphics::display::CGDisplay;
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGMouseButton, EventField,
    ScrollEventUnit,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::CGPoint;
use core_graphics::window::{
    create_description_from_array, create_window_list, kCGNullWindowID,
    kCGWindowListExcludeDesktopElements, kCGWindowListOptionOnScreenOnly,
};
use omni_cua_protocol::{AtomErrorCode, DisplayInfo, PointerButton};

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    /// `HIServices.framework/Headers/AXUIElement.h`: `extern Boolean AXIsProcessTrusted(void);`
    /// where `MacTypes.h` defines `typedef unsigned char Boolean;` (`u8`).
    fn AXIsProcessTrusted() -> u8;
}

#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
    /// `LaunchServices.framework/Headers/LSInfo.h`: returns an owned `CFStringRef` (+1 retain)
    /// or `NULL` for the default handler of `in_url_scheme`.
    fn LSCopyDefaultHandlerForURLScheme(in_url_scheme: CFStringRef) -> CFStringRef;
}

/// Returns whether the current process holds macOS Accessibility permission required to post
/// HID input events (`CGEventPost`).
pub(crate) fn is_accessibility_trusted() -> bool {
    // SAFETY: `AXIsProcessTrusted` takes no pointers or shared state and returns a macOS
    // `Boolean` (`unsigned char` / `u8`; `0` = false, non-zero = true) representing the
    // process's current Accessibility trust status.
    unsafe { AXIsProcessTrusted() != 0 }
}

/// Queries macOS LaunchServices for the bundle identifier of the default `https` URL handler.
pub(crate) fn default_https_browser_bundle_id() -> Option<String> {
    let scheme = CFString::new("https");
    // SAFETY: `scheme.as_concrete_TypeRef()` is a valid non-null `CFStringRef` borrowed for the
    // duration of the FFI call. Per Apple's Create Rule, `LSCopyDefaultHandlerForURLScheme`
    // returns either NULL or an owned `CFStringRef` (+1 retain) which we immediately adopt below.
    let raw = unsafe { LSCopyDefaultHandlerForURLScheme(scheme.as_concrete_TypeRef()) };
    if raw.is_null() {
        return None;
    }
    // SAFETY: `raw` is verified non-null and owned (+1 retain) by this caller per Create Rule;
    // `wrap_under_create_rule` transfers ownership to `CFString` for automatic `CFRelease` on Drop.
    let cf = unsafe { CFString::wrap_under_create_rule(raw) };
    let text = cf.to_string();
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Enumerates all active macOS displays (primary first) with accurate logical origins (including
/// negative secondary monitor origins), physical Retina pixel sizes, and `backingScaleFactor`.
pub(crate) fn list_active_displays() -> Result<Vec<DisplayInfo>, ScanError> {
    let main_id = CGDisplay::main().id;
    let ids = CGDisplay::active_displays()
        .map_err(|code| ScanError::Backend(format!("CGGetActiveDisplayList failed: {code}")))?;
    if ids.is_empty() {
        return Err(ScanError::Backend(
            "no active macOS displays found".to_string(),
        ));
    }

    let mut ordered = Vec::with_capacity(ids.len());
    if ids.contains(&main_id) {
        ordered.push(main_id);
    }
    for id in ids {
        if id != main_id {
            ordered.push(id);
        }
    }

    let mut out = Vec::with_capacity(ordered.len());
    for id in ordered {
        let display = CGDisplay::new(id);
        if let Some(info) = display_to_info(&display, id == main_id) {
            out.push(info);
        }
    }
    if out.is_empty() {
        return Err(ScanError::Backend(
            "no active macOS display reported valid non-zero dimensions".to_string(),
        ));
    }
    Ok(out)
}

fn display_to_info(display: &CGDisplay, is_primary: bool) -> Option<DisplayInfo> {
    let bounds = display.bounds();
    if !bounds.origin.x.is_finite()
        || !bounds.origin.y.is_finite()
        || !bounds.size.width.is_finite()
        || !bounds.size.height.is_finite()
        || bounds.size.width <= 0.0
        || bounds.size.height <= 0.0
    {
        return None;
    }
    let logical_w = bounds.size.width.round().clamp(0.0, f64::from(u32::MAX)) as u32;
    let logical_h = bounds.size.height.round().clamp(0.0, f64::from(u32::MAX)) as u32;
    if logical_w == 0 || logical_h == 0 {
        return None;
    }
    let origin_x = bounds
        .origin
        .x
        .round()
        .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
    let origin_y = bounds
        .origin
        .y
        .round()
        .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;

    let (phys_w, phys_h) = match display.display_mode() {
        Some(mode) if mode.pixel_width() > 0 && mode.pixel_height() > 0 => {
            let pw = u32::try_from(mode.pixel_width()).unwrap_or(logical_w);
            let ph = u32::try_from(mode.pixel_height()).unwrap_or(logical_h);
            (pw, ph)
        }
        _ => (logical_w, logical_h),
    };
    let scale_factor = (f64::from(phys_w) / f64::from(logical_w)).max(1.0) as f32;
    let rotation = rotation_from_degrees(display.rotation());

    Some(DisplayInfo {
        id: Some(display.id.to_string()),
        is_primary,
        origin: [origin_x, origin_y],
        logical_size: [logical_w, logical_h],
        physical_size: [phys_w, phys_h],
        scale_factor,
        rotation,
    })
}

fn hid_event_source() -> Result<CGEventSource, ActionExecError> {
    CGEventSource::new(CGEventSourceStateID::HIDSystemState).map_err(|()| ActionExecError::Driver {
        code: AtomErrorCode::InternalError,
        message: "failed creating macOS CGEventSource".to_string(),
    })
}

/// Queries the current live logical cursor location on the macOS desktop.
pub(crate) fn current_cursor_location() -> Result<(f64, f64), ActionExecError> {
    let source = hid_event_source()?;
    let ev = CGEvent::new(source).map_err(|()| ActionExecError::Driver {
        code: AtomErrorCode::InternalError,
        message: "failed querying macOS cursor location".to_string(),
    })?;
    let pt = ev.location();
    Ok((pt.x, pt.y))
}

/// Posts a pointer move or drag event at the specified 1x logical point.
pub(crate) fn post_pointer_move(
    x: f64,
    y: f64,
    held_button: Option<PointerButton>,
    flags: u64,
) -> Result<(), ActionExecError> {
    let source = hid_event_source()?;
    let (event_type, button) = match held_button {
        Some(PointerButton::Left) => (CGEventType::LeftMouseDragged, CGMouseButton::Left),
        Some(PointerButton::Right) => (CGEventType::RightMouseDragged, CGMouseButton::Right),
        Some(PointerButton::Middle) => (CGEventType::OtherMouseDragged, CGMouseButton::Center),
        _ => (CGEventType::MouseMoved, CGMouseButton::Left),
    };
    let ev =
        CGEvent::new_mouse_event(source, event_type, CGPoint::new(x, y), button).map_err(|()| {
            ActionExecError::Driver {
                code: AtomErrorCode::InternalError,
                message: "failed creating macOS mouse move event".to_string(),
            }
        })?;
    ev.set_flags(CGEventFlags::from_bits_truncate(flags));
    ev.post(CGEventTapLocation::HID);
    Ok(())
}

/// Posts a mouse button press or release event at the specified 1x logical point with an
/// explicit `kCGMouseEventClickState` (`1` single, `2` double, `3` triple).
pub(crate) fn post_mouse_button(
    x: f64,
    y: f64,
    button: PointerButton,
    is_down: bool,
    flags: u64,
    click_state: i64,
) -> Result<(), ActionExecError> {
    let (event_type, cg_btn) = match (button, is_down) {
        (PointerButton::Left, true) => (CGEventType::LeftMouseDown, CGMouseButton::Left),
        (PointerButton::Left, false) => (CGEventType::LeftMouseUp, CGMouseButton::Left),
        (PointerButton::Right, true) => (CGEventType::RightMouseDown, CGMouseButton::Right),
        (PointerButton::Right, false) => (CGEventType::RightMouseUp, CGMouseButton::Right),
        (PointerButton::Middle, true) => (CGEventType::OtherMouseDown, CGMouseButton::Center),
        (PointerButton::Middle, false) => (CGEventType::OtherMouseUp, CGMouseButton::Center),
        (PointerButton::Touch, _) => {
            return Err(ActionExecError::Driver {
                code: AtomErrorCode::UnsupportedOnPlatform,
                message: "PointerButton::Touch is not supported on macOS desktop".to_string(),
            });
        }
    };
    let source = hid_event_source()?;
    let ev =
        CGEvent::new_mouse_event(source, event_type, CGPoint::new(x, y), cg_btn).map_err(|()| {
            ActionExecError::Driver {
                code: AtomErrorCode::InternalError,
                message: "failed creating macOS mouse button event".to_string(),
            }
        })?;
    ev.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, click_state.max(1));
    ev.set_flags(CGEventFlags::from_bits_truncate(flags));
    ev.post(CGEventTapLocation::HID);
    Ok(())
}

/// Posts a 2D pixel scroll wheel event (`dy` vertical, `dx` horizontal).
pub(crate) fn post_wheel(dx: i32, dy: i32) -> Result<(), ActionExecError> {
    let source = hid_event_source()?;
    let ev =
        CGEvent::new_scroll_event(source, ScrollEventUnit::PIXEL, 2, dy, dx, 0).map_err(|()| {
            ActionExecError::Driver {
                code: AtomErrorCode::InternalError,
                message: "failed creating macOS scroll wheel event".to_string(),
            }
        })?;
    ev.post(CGEventTapLocation::HID);
    Ok(())
}

/// Posts a single keyboard press or release event with explicit `CGEventFlags`.
pub(crate) fn post_key(keycode: u16, is_down: bool, flags: u64) -> Result<(), ActionExecError> {
    let source = hid_event_source()?;
    let ev = CGEvent::new_keyboard_event(source, keycode, is_down).map_err(|()| {
        ActionExecError::Driver {
            code: AtomErrorCode::InternalError,
            message: "failed creating macOS keyboard event".to_string(),
        }
    })?;
    ev.set_flags(CGEventFlags::from_bits_truncate(flags));
    ev.post(CGEventTapLocation::HID);
    Ok(())
}

/// Posts one UTF-16 Unicode string chunk (caller guarantees `1..=20` code units and intact
/// surrogate pairs) via `CGEventKeyboardSetUnicodeString` without relying on keyboard layout.
pub(crate) fn post_unicode_chunk(utf16: &[u16]) -> Result<(), ActionExecError> {
    if utf16.is_empty() {
        return Ok(());
    }
    let source = hid_event_source()?;
    let down_source = source.clone();
    post_complete_key_pair(
        move || {
            let down = CGEvent::new_keyboard_event(down_source, 0, true).map_err(|()| {
                ActionExecError::Driver {
                    code: AtomErrorCode::InternalError,
                    message: "failed creating macOS unicode keydown event".to_string(),
                }
            })?;
            down.set_flags(CGEventFlags::CGEventFlagNull);
            down.set_string_from_utf16_unchecked(utf16);
            Ok(down)
        },
        move || {
            let up = CGEvent::new_keyboard_event(source, 0, false).map_err(|()| {
                ActionExecError::Driver {
                    code: AtomErrorCode::InternalError,
                    message: "failed creating macOS unicode keyup event".to_string(),
                }
            })?;
            up.set_flags(CGEventFlags::CGEventFlagNull);
            up.set_string_from_utf16_unchecked(utf16);
            Ok(up)
        },
        |event| event.post(CGEventTapLocation::HID),
    )
}

/// Returns the logical bounds `(x, y, width, height)` of the topmost visible normal (`layer == 0`)
/// on-screen window owned by `target_pid` (excluding tiny helper windows `< 80×80`), using pure
/// in-memory CoreGraphics window list queries (`< 2ms`, zero capture/GPU overhead).
pub(crate) fn top_window_bounds_for_pid(target_pid: i32) -> Option<(f64, f64, f64, f64)> {
    const MIN_WINDOW_EDGE_PT: f64 = 80.0;
    let options = kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements;
    let ids = create_window_list(options, kCGNullWindowID)?;
    let descs = create_description_from_array(ids)?;

    let k_pid = CFString::new("kCGWindowOwnerPID");
    let k_layer = CFString::new("kCGWindowLayer");
    let k_alpha = CFString::new("kCGWindowAlpha");
    let k_bounds = CFString::new("kCGWindowBounds");
    let k_x = CFString::new("X");
    let k_y = CFString::new("Y");
    let k_w = CFString::new("Width");
    let k_h = CFString::new("Height");

    for desc in descs.iter() {
        let Some(pid_val) = desc.find(&k_pid) else {
            continue;
        };
        let Some(pid) = pid_val.downcast::<CFNumber>().and_then(|n| n.to_i32()) else {
            continue;
        };
        if pid != target_pid {
            continue;
        }
        let layer = desc
            .find(&k_layer)
            .and_then(|v| v.downcast::<CFNumber>())
            .and_then(|n| n.to_i32())
            .unwrap_or(-1);
        if layer != 0 {
            continue;
        }
        let alpha = desc
            .find(&k_alpha)
            .and_then(|v| v.downcast::<CFNumber>())
            .and_then(|n| n.to_f64())
            .unwrap_or(1.0);
        if alpha <= 0.0 {
            continue;
        }
        let Some(bounds_val) = desc.find(&k_bounds) else {
            continue;
        };
        let Some(bounds_dict) = bounds_val.downcast::<CFDictionary>() else {
            continue;
        };
        let read_num = |key: &CFString| -> Option<f64> {
            let ptr = bounds_dict.find(key.as_CFTypeRef())?;
            let raw = *ptr;
            if raw.is_null() {
                return None;
            }
            // SAFETY: `raw` is verified non-null and is a borrowed valid `CFTypeRef` owned by
            // `bounds_dict` for this scope (`wrap_under_get_rule` retains it cleanly).
            let cf = unsafe { CFType::wrap_under_get_rule(raw) };
            cf.downcast::<CFNumber>().and_then(|n| n.to_f64())
        };
        let (Some(x), Some(y), Some(w), Some(h)) = (
            read_num(&k_x),
            read_num(&k_y),
            read_num(&k_w),
            read_num(&k_h),
        ) else {
            continue;
        };
        if w >= MIN_WINDOW_EDGE_PT && h >= MIN_WINDOW_EDGE_PT {
            return Some((x, y, w, h));
        }
    }
    None
}
