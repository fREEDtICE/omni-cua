use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Five supported target operating systems.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetOs {
    Macos,
    Windows,
    Linux,
    Android,
    Ios,
}

/// Invalid rotation angle error (only 0, 90, 180, 270 clockwise degrees are valid).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("invalid display rotation {0}; expected one of 0, 90, 180, 270")]
pub struct InvalidRotationError(pub u16);

/// Display orientation in clockwise degrees, serialized as integer `0 | 90 | 180 | 270`
/// per K1 `docs/01-architecture-design.md` §4.1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(try_from = "u16", into = "u16")]
pub enum Rotation {
    #[default]
    Deg0 = 0,
    Deg90 = 90,
    Deg180 = 180,
    Deg270 = 270,
}

impl TryFrom<u16> for Rotation {
    type Error = InvalidRotationError;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Deg0),
            90 => Ok(Self::Deg90),
            180 => Ok(Self::Deg180),
            270 => Ok(Self::Deg270),
            other => Err(InvalidRotationError(other)),
        }
    }
}

impl From<Rotation> for u16 {
    fn from(value: Rotation) -> Self {
        value as u16
    }
}

/// Display geometry metadata for `CoordMapper` across Retina, DPI scaling, multi-monitor, and rotation.
///
/// Both `logical_size` and `physical_size` reflect the current upright orientation (`docs/01` §5).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayInfo {
    /// Stable platform display identifier (e.g., macOS `CGDirectDisplayID`, Windows monitor ID,
    /// Linux X11/Wayland output name). `None` when omitted by legacy v1.1 payloads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Whether this display is the OS primary display (`origin == [0, 0]` on macOS/Windows).
    #[serde(default)]
    pub is_primary: bool,
    /// Monitor origin in virtual desktop coordinate space (may be negative for left/top secondary displays).
    pub origin: [i32; 2],
    /// Current-orientation logical coordinate dimensions (`[width, height]`).
    pub logical_size: [u32; 2],
    /// Current-orientation physical capture frame dimensions (`[width, height]`).
    pub physical_size: [u32; 2],
    /// DPI / Retina scale factor (e.g., `1.0`, `1.5`, `2.0`, `3.0`).
    pub scale_factor: f32,
    /// Clockwise screen rotation in degrees (`0`, `90`, `180`, `270`).
    pub rotation: Rotation,
}

/// Installed application metadata returned by `SystemScanner`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppInfo {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
}

/// Current foreground application / window summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForegroundInfo {
    pub app_id: String,
    pub title: String,
}

/// Standardized read-only environment profile (`docs/01-architecture-design.md` §4.1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceProfile {
    pub os: TargetOs,
    pub display: DisplayInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_browser: Option<AppInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground: Option<ForegroundInfo>,
    #[serde(default)]
    pub installed_apps: Vec<AppInfo>,
}

/// Phase 1 decoupled device endpoint contract (`docs/01-architecture-design.md` §6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DeviceEndpoint {
    LocalDesktop,
    AndroidScrcpy {
        video_addr: String,
        control_addr: String,
        adb_target: String,
    },
    IosWda {
        wda_base_url: String,
        mjpeg_stream_url: String,
        udid: Option<String>,
    },
}

/// Read-only scan request passed across `DeviceNode::scan`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanRequest {
    #[serde(default)]
    pub include_installed_apps: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_query: Option<String>,
}

/// Read-only scan response returned by `DeviceNode::scan`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScanResult {
    pub profile: DeviceProfile,
}
