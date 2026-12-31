use crate::active_state::ActionExecError;
use omni_cua_protocol::{AppInfo, AtomErrorCode, ForegroundInfo, PointerButton};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// macOS `CGEventKeyboardSetUnicodeString` hard limit per event (UTF-16 code units).
pub const MACOS_CGEVENT_MAX_UTF16_UNITS: usize = 20;
const MACOS_DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(500);
const MACOS_DOUBLE_CLICK_RADIUS_PT: f64 = 4.0;
const MACOS_MAX_CLICK_STATE: i64 = 3;

const KNOWN_BROWSER_BUNDLE_IDS: [&str; 9] = [
    "com.apple.Safari",
    "company.thebrowser.Browser",
    "com.google.Chrome",
    "org.mozilla.firefox",
    "com.microsoft.edgemac",
    "com.brave.Browser",
    "com.operasoftware.Opera",
    "com.vivaldi.Vivaldi",
    "com.kagi.kagimacOS",
];

/// Parses a macOS application `Info.plist` (XML or binary format) into a standardized [`AppInfo`].
pub fn parse_app_info_plist(plist_bytes: &[u8]) -> Option<AppInfo> {
    let dict: plist::Dictionary = plist::from_bytes(plist_bytes).ok()?;
    let id = dict
        .get("CFBundleIdentifier")
        .and_then(plist::Value::as_string)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();

    let name = dict
        .get("CFBundleDisplayName")
        .and_then(plist::Value::as_string)
        .or_else(|| dict.get("CFBundleName").and_then(plist::Value::as_string))
        .or_else(|| {
            dict.get("CFBundleExecutable")
                .and_then(plist::Value::as_string)
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| fallback_name_from_bundle_id(&id));

    let category = detect_app_category(&id, &dict);
    Some(AppInfo { id, name, category })
}

/// Derives a readable fallback name from a reverse-DNS bundle identifier (e.g. `com.apple.Safari` -> `Safari`).
pub(crate) fn fallback_name_from_bundle_id(bundle_id: &str) -> String {
    bundle_id
        .rsplit('.')
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(bundle_id)
        .to_string()
}

fn detect_app_category(bundle_id: &str, dict: &plist::Dictionary) -> Option<String> {
    if KNOWN_BROWSER_BUNDLE_IDS
        .iter()
        .any(|known| known.eq_ignore_ascii_case(bundle_id))
        || handles_https_url_scheme(dict)
    {
        return Some("browser".to_string());
    }
    dict.get("LSApplicationCategoryType")
        .and_then(plist::Value::as_string)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|raw| {
            raw.strip_prefix("public.app-category.")
                .unwrap_or(raw)
                .to_string()
        })
}

fn handles_https_url_scheme(dict: &plist::Dictionary) -> bool {
    let Some(url_types) = dict
        .get("CFBundleURLTypes")
        .and_then(plist::Value::as_array)
    else {
        return false;
    };
    let mut handles_http = false;
    let mut handles_https = false;
    for entry in url_types {
        let Some(entry_dict) = entry.as_dictionary() else {
            continue;
        };
        let Some(schemes) = entry_dict
            .get("CFBundleURLSchemes")
            .and_then(plist::Value::as_array)
        else {
            continue;
        };
        for scheme in schemes {
            if let Some(s) = scheme.as_string() {
                if s.eq_ignore_ascii_case("http") {
                    handles_http = true;
                } else if s.eq_ignore_ascii_case("https") {
                    handles_https = true;
                }
            }
        }
    }
    handles_http && handles_https
}

/// Parses output of `/usr/bin/lsappinfo info -only bundleid -only name -app Front` into [`ForegroundInfo`].
pub fn parse_lsappinfo_front(raw: &str) -> Option<ForegroundInfo> {
    let mut app_id: Option<String> = None;
    let mut title: Option<String> = None;

    for line in raw.lines() {
        let trimmed = line.trim();
        let Some((lhs, rhs)) = trimmed.split_once('=') else {
            continue;
        };
        let key = unquote_lsappinfo_value(lhs.trim());
        let val = unquote_lsappinfo_value(rhs.trim());
        if val.is_empty() {
            continue;
        }
        match key.as_str() {
            "CFBundleIdentifier" | "bundleid" => app_id = Some(val),
            "LSDisplayName" | "CFBundleName" | "name"
                if title.is_none() || key == "LSDisplayName" =>
            {
                title = Some(val);
            }
            _ => {}
        }
    }

    let app_id = app_id?;
    let title = title.unwrap_or_else(|| fallback_name_from_bundle_id(&app_id));
    Some(ForegroundInfo { app_id, title })
}

/// Parses `"pid"=12345` from `/usr/bin/lsappinfo info -only pid ...`.
pub fn parse_lsappinfo_pid(raw: &str) -> Option<i32> {
    for line in raw.lines() {
        let Some((lhs, rhs)) = line.trim().split_once('=') else {
            continue;
        };
        if unquote_lsappinfo_value(lhs) == "pid"
            && let Ok(pid) = unquote_lsappinfo_value(rhs).parse::<i32>()
            && pid > 0
        {
            return Some(pid);
        }
    }
    None
}

fn unquote_lsappinfo_value(token: &str) -> String {
    let trimmed = token.trim();
    if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        inner.replace("\\\"", "\"").replace("\\\\", "\\")
    } else if trimmed == "[ NULL ]" {
        String::new()
    } else {
        trimmed.to_string()
    }
}

/// Deduplicates `AppInfo` entries by `id`, filters by optional case-insensitive substring query,
/// and sorts deterministically by `(name_lowercase, id)`.
pub fn filter_and_sort_apps(apps: Vec<AppInfo>, query: Option<&str>) -> Vec<AppInfo> {
    let mut dedup: BTreeMap<String, AppInfo> = BTreeMap::new();
    for app in apps {
        dedup.entry(app.id.clone()).or_insert(app);
    }

    let needle = query.map(|q| q.trim().to_ascii_lowercase());
    let mut out: Vec<AppInfo> = dedup
        .into_values()
        .filter(|app| match needle.as_deref() {
            None | Some("") => true,
            Some(q) => {
                app.id.to_ascii_lowercase().contains(q)
                    || app.name.to_ascii_lowercase().contains(q)
                    || app
                        .category
                        .as_deref()
                        .is_some_and(|c| c.to_ascii_lowercase().contains(q))
            }
        })
        .collect();
    out.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    out
}

/// Validates a URL before passing it to `/usr/bin/open` (strictly `http://` or `https://`,
/// rejecting control chars and flag-injection prefixes).
pub fn validate_open_url(url: &str) -> Result<&str, ActionExecError> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err(ActionExecError::Driver {
            code: AtomErrorCode::InternalError,
            message: "os_open url must not be empty".to_string(),
        });
    }
    if trimmed.chars().any(char::is_control) {
        return Err(ActionExecError::Driver {
            code: AtomErrorCode::InternalError,
            message: "os_open url must not contain control characters".to_string(),
        });
    }
    let lower = trimmed.to_ascii_lowercase();
    if !(lower.starts_with("https://") || lower.starts_with("http://")) {
        return Err(ActionExecError::Driver {
            code: AtomErrorCode::UnsupportedOnPlatform,
            message: "os_open url must use http:// or https:// scheme".to_string(),
        });
    }
    Ok(trimmed)
}

/// Validates a macOS bundle identifier before passing to `/usr/bin/open -b <bundle_id>`.
pub fn validate_bundle_id(bundle_id: &str) -> Result<&str, ActionExecError> {
    let trimmed = bundle_id.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') || trimmed.chars().any(char::is_control) {
        return Err(ActionExecError::Driver {
            code: AtomErrorCode::AppNotFound,
            message: format!("invalid macOS bundle identifier '{bundle_id}'"),
        });
    }
    Ok(trimmed)
}

/// A single Unicode scalar encoded as UTF-16 for one `CGEventKeyboardSetUnicodeString`
/// payload. Every payload is 1 or 2 code units, so it never splits a surrogate pair and
/// always fits within [`MACOS_CGEVENT_MAX_UTF16_UNITS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CgEventUnicodeScalar {
    units: [u16; 2],
    len: usize,
}

impl CgEventUnicodeScalar {
    /// Returns this scalar's UTF-16 code units.
    pub fn as_utf16(&self) -> &[u16] {
        &self.units[..self.len]
    }
}

/// Lazily yields one complete Unicode scalar per macOS CGEvent keyboard payload.
pub fn unicode_scalars_for_cgevent(text: &str) -> impl Iterator<Item = CgEventUnicodeScalar> + '_ {
    text.chars().map(|ch| {
        let mut units = [0u16; 2];
        let len = ch.encode_utf16(&mut units).len();
        CgEventUnicodeScalar { units, len }
    })
}

/// Invokes `post_scalar` once per Unicode scalar in `text` (one complete down/up event pair
/// per call), yielding cooperatively between pairs so an outer cancellable `select!` can stop
/// long inputs without ever splitting a down/up pair across an `.await`.
pub async fn post_text_input_scalars<F>(
    text: &str,
    mut post_scalar: F,
) -> Result<(), ActionExecError>
where
    F: FnMut(&[u16]) -> Result<(), ActionExecError>,
{
    for scalar in unicode_scalars_for_cgevent(text) {
        post_scalar(scalar.as_utf16())?;
        tokio::task::yield_now().await;
    }
    Ok(())
}

/// Builds and configures both halves of one key event pair before synchronously posting them
/// in `down` then `up` order. If either construction fails, neither half is posted.
pub fn post_complete_key_pair<E, BuildDown, BuildUp, Post>(
    build_down: BuildDown,
    build_up: BuildUp,
    mut post: Post,
) -> Result<(), ActionExecError>
where
    BuildDown: FnOnce() -> Result<E, ActionExecError>,
    BuildUp: FnOnce() -> Result<E, ActionExecError>,
    Post: FnMut(&E),
{
    let down = build_down()?;
    let up = build_up()?;
    post(&down);
    post(&up);
    Ok(())
}

/// Splits `text` into one UTF-16 payload per Unicode scalar, never splitting surrogate pairs
/// and always respecting [`MACOS_CGEVENT_MAX_UTF16_UNITS`]. Retained for tests; production
/// text input reuses [`unicode_scalars_for_cgevent`] directly.
pub fn chunk_utf16_for_cgevent(text: &str) -> Vec<Vec<u16>> {
    unicode_scalars_for_cgevent(text)
        .map(|scalar| scalar.as_utf16().to_vec())
        .collect()
}

/// Parses stdout of `/usr/bin/lsappinfo front` into a valid ASN token (e.g. `ASN:0x0-0x3003:`).
pub fn parse_lsappinfo_front_asn(raw: &str) -> Option<String> {
    let token = raw.lines().map(str::trim).find(|line| !line.is_empty())?;
    if token.eq_ignore_ascii_case("[ null ]")
        || token.starts_with('-')
        || token.chars().any(char::is_whitespace)
    {
        return None;
    }
    Some(token.to_string())
}

/// Scans `.app` bundles across candidate application directories (depth 0 + one nested non-symlink
/// subdirectory such as `Utilities`). Follows symlinks on leaf `.app` entries so macOS 13+
/// Cryptex symlinks (e.g. `/Applications/Safari.app`) and Homebrew Cask symlinks are discovered.
pub fn scan_app_bundles(dirs: &[PathBuf]) -> Vec<AppInfo> {
    let mut apps = Vec::new();
    for dir in dirs {
        scan_dir_shallow(dir, 0, &mut apps);
    }
    apps
}

fn scan_dir_shallow(dir: &Path, depth: u8, out: &mut Vec<AppInfo>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_app_bundle = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app"));
        if is_app_bundle {
            // Leaf `.app` bundles may be symlinks (macOS 13+ Cryptex Safari, Homebrew Casks).
            // `path.is_dir()` follows the symlink safely without recursing further.
            if path.is_dir() {
                let plist_path = path.join("Contents").join("Info.plist");
                if let Ok(bytes) = std::fs::read(&plist_path)
                    && let Some(app) = parse_app_info_plist(&bytes)
                {
                    out.push(app);
                }
            }
            continue;
        }

        if depth == 0
            && let Ok(file_type) = entry.file_type()
            && !file_type.is_symlink()
            && file_type.is_dir()
        {
            // Inspect one nested level (e.g. `/Applications/Utilities`, `/System/Applications/Utilities`).
            scan_dir_shallow(&path, 1, out);
        }
    }
}

/// Tracks macOS `kCGMouseEventClickState` across sequential atomic `PointerDown`/`PointerUp`
/// calls so `AtomComposer::double_click` delivers genuine `clickCount = 2` events on macOS.
#[derive(Debug, Default)]
pub struct ClickStateTracker {
    last_down: Option<(PointerButton, (f64, f64), Instant, i64)>,
    active_count: i64,
}

impl ClickStateTracker {
    pub fn next_click_state(
        &mut self,
        button: PointerButton,
        pos: (f64, f64),
        is_down: bool,
        now: Instant,
    ) -> i64 {
        if is_down {
            let count = match self.last_down {
                Some((prev_btn, prev_pos, prev_at, prev_count))
                    if prev_btn == button
                        && now.saturating_duration_since(prev_at) <= MACOS_DOUBLE_CLICK_WINDOW
                        && (pos.0 - prev_pos.0).hypot(pos.1 - prev_pos.1)
                            <= MACOS_DOUBLE_CLICK_RADIUS_PT =>
                {
                    prev_count.saturating_add(1).min(MACOS_MAX_CLICK_STATE)
                }
                _ => 1,
            };
            self.last_down = Some((button, pos, now, count));
            self.active_count = count;
            count
        } else {
            self.active_count.max(1)
        }
    }
}

/// Maps `CGDisplay::rotation()` degrees (`f64`) into canonical K2 [`omni_cua_protocol::Rotation`].
pub fn rotation_from_degrees(degrees: f64) -> omni_cua_protocol::Rotation {
    if !degrees.is_finite() {
        return omni_cua_protocol::Rotation::Deg0;
    }
    let normalized = ((degrees.round() as i64).rem_euclid(360)) as u16;
    omni_cua_protocol::Rotation::try_from(normalized).unwrap_or(omni_cua_protocol::Rotation::Deg0)
}
