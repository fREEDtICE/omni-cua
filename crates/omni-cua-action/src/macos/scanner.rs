use crate::coord_mapper::display_for_logical_rect;
use crate::macos::ffi;
use crate::macos::parse::{
    fallback_name_from_bundle_id, filter_and_sort_apps, parse_lsappinfo_front,
    parse_lsappinfo_front_asn, parse_lsappinfo_pid, scan_app_bundles, validate_bundle_id,
};
use crate::scanner::{ScanError, SystemScanner};
use async_trait::async_trait;
use omni_cua_protocol::{
    AppInfo, DeviceProfile, DisplayInfo, ForegroundInfo, ScanRequest, ScanResult, TargetOs,
};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(3);

/// Pure read-only macOS environment scanner (`docs/01-architecture-design.md` §4.1 & §5).
///
/// Inspects CoreGraphics display geometry, LaunchServices default HTTPS browser,
/// `/Applications` + `/System/Applications` + `~/Applications` `Info.plist` manifests (including
/// macOS 13+ Cryptex `.app` symlinks such as `/Applications/Safari.app`), and two-step
/// `lsappinfo front` + `lsappinfo info` foreground application state. Zero `unsafe` in this module.
#[derive(Debug, Clone, Copy, Default)]
pub struct MacosSystemScanner;

impl MacosSystemScanner {
    pub fn new() -> Self {
        Self
    }

    /// Enumerates all active macOS displays (primary first), including negative secondary monitor origins.
    pub fn list_displays(&self) -> Result<Vec<DisplayInfo>, ScanError> {
        ffi::list_active_displays()
    }

    /// Lightweight on-demand display lookup for `app_id` (or the frontmost app when `None`).
    ///
    /// A single monitor still requires evidence that the app has a visible window.
    pub async fn locate_app_display(
        &self,
        app_id: Option<&str>,
    ) -> Result<Option<DisplayInfo>, ScanError> {
        let displays = self.list_displays()?;
        let pid = match app_id {
            Some(raw_id) => match validate_bundle_id(raw_id) {
                Ok(valid) => query_pid_for_bundle_id(valid).await,
                Err(_) => None,
            },
            None => query_front_pid().await,
        };
        Ok(window_display(
            &displays,
            pid.and_then(ffi::top_window_bounds_for_pid),
        ))
    }

    fn candidate_app_dirs() -> Vec<PathBuf> {
        let mut dirs = vec![
            PathBuf::from("/Applications"),
            PathBuf::from("/System/Applications"),
        ];
        if let Ok(home) = std::env::var("HOME")
            && !home.trim().is_empty()
        {
            dirs.push(PathBuf::from(home).join("Applications"));
        }
        dirs
    }
}

fn window_display(
    displays: &[DisplayInfo],
    bounds: Option<(f64, f64, f64, f64)>,
) -> Option<DisplayInfo> {
    let (x, y, w, h) = bounds?;
    display_for_logical_rect(x, y, w, h, displays).cloned()
}

#[async_trait]
impl SystemScanner for MacosSystemScanner {
    async fn scan(&self, req: &ScanRequest) -> Result<ScanResult, ScanError> {
        let displays = self.list_displays()?;
        let primary_display = displays
            .into_iter()
            .next()
            .ok_or_else(|| ScanError::Backend("no active macOS display".to_string()))?;

        let default_browser_id = ffi::default_https_browser_bundle_id();
        let need_apps =
            req.include_installed_apps || req.app_query.is_some() || default_browser_id.is_some();

        let (all_apps_res, foreground) = tokio::join!(
            async {
                if need_apps {
                    let dirs = Self::candidate_app_dirs();
                    tokio::task::spawn_blocking(move || scan_app_bundles(&dirs))
                        .await
                        .map_err(|err| ScanError::Backend(format!("app scan task failed: {err}")))
                } else {
                    Ok(Vec::new())
                }
            },
            query_foreground_app(),
        );
        let all_apps = all_apps_res?;

        let default_browser = default_browser_id.map(|bundle_id| {
            all_apps
                .iter()
                .find(|app| app.id.eq_ignore_ascii_case(&bundle_id))
                .cloned()
                .unwrap_or_else(|| AppInfo {
                    name: fallback_name_from_bundle_id(&bundle_id),
                    id: bundle_id,
                    category: Some("browser".to_string()),
                })
        });

        let installed_apps = if req.include_installed_apps || req.app_query.is_some() {
            filter_and_sort_apps(all_apps, req.app_query.as_deref())
        } else {
            Vec::new()
        };

        Ok(ScanResult {
            profile: DeviceProfile {
                os: TargetOs::Macos,
                display: primary_display,
                default_browser,
                foreground,
                installed_apps,
            },
        })
    }
}

async fn run_lsappinfo(args: &[&str]) -> Option<String> {
    let child = Command::new("/usr/bin/lsappinfo")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let output = tokio::time::timeout(COMMAND_TIMEOUT, child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

async fn query_foreground_app() -> Option<ForegroundInfo> {
    let front_raw = run_lsappinfo(&["front"]).await?;
    let asn = parse_lsappinfo_front_asn(&front_raw)?;
    let info_raw = run_lsappinfo(&["info", "-only", "bundleid", "-only", "name", &asn]).await?;
    parse_lsappinfo_front(&info_raw)
}

async fn query_front_pid() -> Option<i32> {
    let front_raw = run_lsappinfo(&["front"]).await?;
    let asn = parse_lsappinfo_front_asn(&front_raw)?;
    let info_raw = run_lsappinfo(&["info", "-only", "pid", &asn]).await?;
    parse_lsappinfo_pid(&info_raw)
}

async fn query_pid_for_bundle_id(bundle_id: &str) -> Option<i32> {
    let info_raw = run_lsappinfo(&["info", "-only", "pid", "-app", bundle_id]).await?;
    parse_lsappinfo_pid(&info_raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_display_is_not_evidence_of_an_app_window() {
        let display = DisplayInfo {
            id: Some("primary".to_owned()),
            is_primary: true,
            origin: [0, 0],
            logical_size: [640, 400],
            physical_size: [1280, 800],
            scale_factor: 2.0,
            rotation: Default::default(),
        };
        let screens = std::slice::from_ref(&display);
        assert_eq!(window_display(screens, None), None);
        assert_eq!(window_display(screens, Some((10.0, 20.0, 0.0, 10.0))), None);
        assert_eq!(
            window_display(screens, Some((10.0, 20.0, 100.0, 100.0))).as_ref(),
            Some(&display)
        );
    }
}
