use omni_cua_protocol::{DisplayInfo, NormalizedCoord, Rotation};
use thiserror::Error;

/// Errors returned when display geometry or input coordinates are invalid.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CoordMapError {
    #[error("display dimensions must be non-zero")]
    ZeroDisplaySize,
    #[error("display scale_factor must be finite and positive")]
    InvalidScaleFactor,
    #[error("virtual desktop dimensions must be non-zero")]
    ZeroVirtualDesktop,
    #[error("coordinate must be finite and within [0.0, 1.0]")]
    InvalidNormalizedCoord,
}

/// Bounds of the combined Windows virtual desktop (`SM_XVIRTUALSCREEN`, `SM_YVIRTUALSCREEN`,
/// `SM_CXVIRTUALSCREEN`, `SM_CYVIRTUALSCREEN`) in **physical pixels** under
/// `PER_MONITOR_AWARE_V2` (`docs/01-architecture-design.md` §5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualDesktopBounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Pure, deterministic coordinate mapper handling Retina 2x/3x, Windows `PER_MONITOR_AWARE_V2`
/// physical virtual desktop (`0..=65535`), negative secondary monitor origins, and 0/90/180/270°
/// upright display orientations.
///
/// Convention (`docs/01` §5): `DisplayInfo.logical_size` and `DisplayInfo.physical_size` always
/// represent the **current upright orientation** reported by the OS (macOS `CGDisplayBounds`,
/// iOS WDA `GET /window/size`, Android `scrcpy`, Windows `GetMonitorInfoW`).
#[derive(Debug, Clone, PartialEq)]
pub struct CoordMapper {
    display: DisplayInfo,
}

impl CoordMapper {
    pub fn new(display: DisplayInfo) -> Result<Self, CoordMapError> {
        if display.logical_size[0] == 0
            || display.logical_size[1] == 0
            || display.physical_size[0] == 0
            || display.physical_size[1] == 0
        {
            return Err(CoordMapError::ZeroDisplaySize);
        }
        if !display.scale_factor.is_finite() || display.scale_factor <= 0.0 {
            return Err(CoordMapError::InvalidScaleFactor);
        }
        Ok(Self { display })
    }

    pub fn display(&self) -> &DisplayInfo {
        &self.display
    }

    /// Maps upright visual normalized `[0.0, 1.0]` coordinates into unrotated raw hardware panel
    /// normalized `[0.0, 1.0]` coordinates (only for drivers whose raw touch digitizer does not
    /// auto-rotate with the OS orientation).
    pub fn upright_to_raw_panel(
        x: NormalizedCoord,
        y: NormalizedCoord,
        rotation: Rotation,
    ) -> (f64, f64) {
        let nx = f64::from(x.get());
        let ny = f64::from(y.get());
        match rotation {
            Rotation::Deg0 => (nx, ny),
            Rotation::Deg90 => (ny, 1.0 - nx),
            Rotation::Deg180 => (1.0 - nx, 1.0 - ny),
            Rotation::Deg270 => (1.0 - ny, nx),
        }
    }

    /// Inverse of [`Self::upright_to_raw_panel`].
    pub fn raw_panel_to_upright(rx: f64, ry: f64, rotation: Rotation) -> (f64, f64) {
        match rotation {
            Rotation::Deg0 => (rx, ry),
            Rotation::Deg90 => (1.0 - ry, rx),
            Rotation::Deg180 => (1.0 - rx, 1.0 - ry),
            Rotation::Deg270 => (ry, 1.0 - rx),
        }
    }

    /// Maps upright normalized `[0.0, 1.0]` visual coordinates to current-orientation OS logical
    /// points (macOS `CGEvent` and iOS WDA), including negative secondary monitor origins.
    pub fn to_logical_point(&self, x: NormalizedCoord, y: NormalizedCoord) -> (f64, f64) {
        let w = f64::from(self.display.logical_size[0]);
        let h = f64::from(self.display.logical_size[1]);
        let ox = f64::from(self.display.origin[0]);
        let oy = f64::from(self.display.origin[1]);
        (ox + f64::from(x.get()) * w, oy + f64::from(y.get()) * h)
    }

    /// Inverse mapping from OS logical points back to upright visual normalized `[0.0, 1.0]`.
    pub fn from_logical_point(
        &self,
        lx: f64,
        ly: f64,
    ) -> Result<(NormalizedCoord, NormalizedCoord), CoordMapError> {
        if !lx.is_finite() || !ly.is_finite() {
            return Err(CoordMapError::InvalidNormalizedCoord);
        }
        let w = f64::from(self.display.logical_size[0]);
        let h = f64::from(self.display.logical_size[1]);
        let nx = NormalizedCoord::clamped(
            (((lx - f64::from(self.display.origin[0])) / w).clamp(0.0, 1.0)) as f32,
        )
        .map_err(|_| CoordMapError::InvalidNormalizedCoord)?;
        let ny = NormalizedCoord::clamped(
            (((ly - f64::from(self.display.origin[1])) / h).clamp(0.0, 1.0)) as f32,
        )
        .map_err(|_| CoordMapError::InvalidNormalizedCoord)?;
        Ok((nx, ny))
    }

    /// Maps upright normalized `[0.0, 1.0]` visual coordinates to current-orientation physical
    /// pixels (`0..physical_size`, used by Android `scrcpy` binary control socket & frame lookup).
    pub fn to_physical_pixel(&self, x: NormalizedCoord, y: NormalizedCoord) -> (u32, u32) {
        let max_x = f64::from(self.display.physical_size[0].saturating_sub(1));
        let max_y = f64::from(self.display.physical_size[1].saturating_sub(1));
        let px = (f64::from(x.get()) * max_x).round().clamp(0.0, max_x) as u32;
        let py = (f64::from(y.get()) * max_y).round().clamp(0.0, max_y) as u32;
        (px, py)
    }

    /// Maps upright normalized `[0.0, 1.0]` visual coordinates to Windows `SendInput`
    /// `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK` integer space `0..=65535`.
    ///
    /// Under `PER_MONITOR_AWARE_V2`, both monitor `origin` / `physical_size` and
    /// `VirtualDesktopBounds` (`SM_*VIRTUALSCREEN`) are in physical desktop pixels, so DPI
    /// scaling (125% / 150% / 200%) introduces zero shrink error.
    pub fn to_windows_virtual_desk(
        &self,
        x: NormalizedCoord,
        y: NormalizedCoord,
        desktop: VirtualDesktopBounds,
    ) -> Result<(u16, u16), CoordMapError> {
        if desktop.width == 0 || desktop.height == 0 {
            return Err(CoordMapError::ZeroVirtualDesktop);
        }
        let phys_x = f64::from(self.display.origin[0])
            + f64::from(x.get()) * f64::from(self.display.physical_size[0]);
        let phys_y = f64::from(self.display.origin[1])
            + f64::from(y.get()) * f64::from(self.display.physical_size[1]);

        let rel_x = ((phys_x - f64::from(desktop.x)) / f64::from(desktop.width)).clamp(0.0, 1.0);
        let rel_y = ((phys_y - f64::from(desktop.y)) / f64::from(desktop.height)).clamp(0.0, 1.0);
        let vx = (rel_x * 65535.0).round().clamp(0.0, 65535.0) as u16;
        let vy = (rel_y * 65535.0).round().clamp(0.0, 65535.0) as u16;
        Ok((vx, vy))
    }
}
