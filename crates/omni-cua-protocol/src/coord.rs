use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Validation error for normalized coordinates and rectangles.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CoordError {
    #[error("coordinate {axis} must be finite and within [0.0, 1.0]")]
    OutOfRange { axis: &'static str },
    #[error("rectangle dimensions must be finite, non-negative, and stay within [0.0, 1.0]")]
    InvalidRect,
}

/// Finite normalized coordinate guaranteed to lie within `[0.0, 1.0]`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "f32", into = "f32")]
pub struct NormalizedCoord(f32);

impl NormalizedCoord {
    pub const ZERO: Self = Self(0.0);
    pub const ONE: Self = Self(1.0);

    pub fn new(value: f32) -> Result<Self, CoordError> {
        if !value.is_finite() || !(0.0..=1.0).contains(&value) {
            return Err(CoordError::OutOfRange { axis: "coord" });
        }
        Ok(Self(value))
    }

    /// Clamps any finite float into `[0.0, 1.0]`, returning `Err` only for `NaN`/`Inf`.
    pub fn clamped(value: f32) -> Result<Self, CoordError> {
        if !value.is_finite() {
            return Err(CoordError::OutOfRange { axis: "coord" });
        }
        Ok(Self(value.clamp(0.0, 1.0)))
    }

    pub const fn get(self) -> f32 {
        self.0
    }
}

impl TryFrom<f32> for NormalizedCoord {
    type Error = CoordError;

    fn try_from(value: f32) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<NormalizedCoord> for f32 {
    fn from(value: NormalizedCoord) -> Self {
        value.0
    }
}

#[derive(Deserialize)]
struct RectNormRaw {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

/// Normalized dirty bounding box in `[0.0, 1.0]` screen coordinates (L1 & L3 protocol).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RectNormRaw")]
pub struct RectNorm {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl TryFrom<RectNormRaw> for RectNorm {
    type Error = CoordError;

    fn try_from(raw: RectNormRaw) -> Result<Self, Self::Error> {
        Self::new(raw.x, raw.y, raw.width, raw.height)
    }
}

impl RectNorm {
    pub fn new(x: f32, y: f32, width: f32, height: f32) -> Result<Self, CoordError> {
        if !x.is_finite() || !y.is_finite() || !width.is_finite() || !height.is_finite() {
            return Err(CoordError::InvalidRect);
        }
        if x < 0.0 || y < 0.0 || width < 0.0 || height < 0.0 {
            return Err(CoordError::InvalidRect);
        }
        // Allow tiny IEEE-754 float rounding margin at the boundary.
        if x + width > 1.000_1 || y + height > 1.000_1 {
            return Err(CoordError::InvalidRect);
        }
        Ok(Self {
            x: x.clamp(0.0, 1.0),
            y: y.clamp(0.0, 1.0),
            width: width.clamp(0.0, 1.0),
            height: height.clamp(0.0, 1.0),
        })
    }
}
