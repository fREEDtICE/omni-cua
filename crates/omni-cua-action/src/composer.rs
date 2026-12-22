use omni_cua_protocol::{AtomOp, KeyCode, NormalizedCoord, PointerButton};

/// Maximum gesture duration permitted for interpolated drags/pinches (prevents OOM on untrusted input).
pub const MAX_GESTURE_DURATION_MS: u32 = 30_000;

/// Pure deterministic macro-to-atom expander (`docs/01-architecture-design.md` §4.3).
///
/// Guarantees identical gesture semantics and balanced `Down`/`Up` pairs across all 5 OS targets.
#[derive(Debug, Default, Clone, Copy)]
pub struct AtomComposer;

impl AtomComposer {
    pub fn click(x: NormalizedCoord, y: NormalizedCoord) -> Vec<AtomOp> {
        Self::press_at(x, y, PointerButton::Left, 30)
    }

    pub fn double_click(x: NormalizedCoord, y: NormalizedCoord) -> Vec<AtomOp> {
        let mut ops = Self::click(x, y);
        ops.push(AtomOp::Sleep { ms: 50 });
        ops.extend(Self::click(x, y));
        ops
    }

    pub fn right_click(x: NormalizedCoord, y: NormalizedCoord) -> Vec<AtomOp> {
        Self::press_at(x, y, PointerButton::Right, 30)
    }

    pub fn long_press(x: NormalizedCoord, y: NormalizedCoord, hold_ms: u32) -> Vec<AtomOp> {
        Self::press_at(x, y, PointerButton::Touch, hold_ms)
    }

    fn press_at(
        x: NormalizedCoord,
        y: NormalizedCoord,
        button: PointerButton,
        hold_ms: u32,
    ) -> Vec<AtomOp> {
        vec![
            AtomOp::PointerMove {
                x: x.get(),
                y: y.get(),
                pointer_id: 0,
            },
            AtomOp::PointerDown {
                button,
                pointer_id: 0,
            },
            AtomOp::Sleep { ms: hold_ms },
            AtomOp::PointerUp {
                button,
                pointer_id: 0,
            },
        ]
    }

    /// Deterministic linear drag interpolation in 10ms steps (clamped to `MAX_GESTURE_DURATION_MS`).
    pub fn drag(
        start: (NormalizedCoord, NormalizedCoord),
        end: (NormalizedCoord, NormalizedCoord),
        duration_ms: u32,
        button: PointerButton,
    ) -> Vec<AtomOp> {
        let steps = (duration_ms.min(MAX_GESTURE_DURATION_MS) / 10).max(1);
        let mut ops = Vec::with_capacity(usize::try_from(steps).unwrap_or(1) * 2 + 3);
        ops.push(AtomOp::PointerMove {
            x: start.0.get(),
            y: start.1.get(),
            pointer_id: 0,
        });
        ops.push(AtomOp::PointerDown {
            button,
            pointer_id: 0,
        });
        for i in 1..=steps {
            let t = i as f32 / steps as f32;
            let x = (start.0.get() + (end.0.get() - start.0.get()) * t).clamp(0.0, 1.0);
            let y = (start.1.get() + (end.1.get() - start.1.get()) * t).clamp(0.0, 1.0);
            ops.push(AtomOp::PointerMove {
                x,
                y,
                pointer_id: 0,
            });
            ops.push(AtomOp::Sleep { ms: 10 });
        }
        ops.push(AtomOp::PointerUp {
            button,
            pointer_id: 0,
        });
        ops
    }

    /// Radius is a fraction of the shorter image dimension. Require an explicit
    /// viewport for offline replay and never clip an out-of-bounds stroke.
    pub fn circle(
        (x, y): (f64, f64),
        radius: f64,
        (width, height): (u32, u32),
        segments: u32,
        duration_ms: u32,
    ) -> Result<Vec<AtomOp>, &'static str> {
        if width == 0 || height == 0 || !(16..=1024).contains(&segments) {
            return Err("expected nonempty viewport and 16..=1024 circle segments");
        }
        let pixels = f64::from(width.min(height)) * radius;
        let (rx, ry) = (pixels / f64::from(width), pixels / f64::from(height));
        // Test in the original precision before rounding the sampled points to f32.
        let fits =
            |c: f64, r: f64| c.is_finite() && c + f64::EPSILON >= r && c + r <= 1. + f64::EPSILON;
        if !(0.0..=0.5).contains(&radius) || pixels < 1. || !fits(x, rx) || !fits(y, ry) {
            return Err("circle must fit on screen with at least one pixel of radius");
        }
        let mut points = Vec::with_capacity(segments as usize + 1);
        for i in 0..=segments {
            let angle = std::f64::consts::TAU * f64::from(i % segments) / f64::from(segments);
            let coord = |v: f64| {
                NormalizedCoord::new(v.clamp(0., 1.) as f32)
                    .map_err(|_| "invalid circle coordinate")
            };
            points.push((coord(x + rx * angle.cos())?, coord(y + ry * angle.sin())?));
        }
        Self::draw_path(&points, duration_ms)
    }

    /// One uninterrupted stroke along caller-supplied normalized points. Distribute
    /// integer millisecond remainders without adding a second interpolation pass.
    pub fn draw_path(
        points: &[(NormalizedCoord, NormalizedCoord)],
        duration_ms: u32,
    ) -> Result<Vec<AtomOp>, &'static str> {
        let Some((&start, tail)) = points.split_first() else {
            return Err("path requires at least two points");
        };
        let segments = u32::try_from(tail.len()).map_err(|_| "path too long")?;
        if segments == 0
            || duration_ms > MAX_GESTURE_DURATION_MS
            || (duration_ms != 0 && duration_ms < segments)
        {
            return Err(
                "path requires two or more points and 0 or 1..=30000 ms with at least 1 ms per segment",
            );
        }
        let move_to = |(x, y): (NormalizedCoord, NormalizedCoord)| AtomOp::PointerMove {
            x: x.get(),
            y: y.get(),
            pointer_id: 0,
        };
        let mut ops = vec![
            move_to(start),
            AtomOp::PointerDown {
                button: PointerButton::Left,
                pointer_id: 0,
            },
        ];
        let mut carry = 0;
        for &point in tail {
            if duration_ms != 0 {
                carry += duration_ms;
                ops.push(AtomOp::Sleep {
                    ms: carry / segments,
                });
                carry %= segments;
            }
            ops.push(move_to(point));
        }
        ops.push(AtomOp::PointerUp {
            button: PointerButton::Left,
            pointer_id: 0,
        });
        Ok(ops)
    }

    /// Deterministic two-finger pinch gesture (`pointer_id = 0` and `pointer_id = 1`, clamped to `MAX_GESTURE_DURATION_MS`).
    pub fn pinch(
        finger0_start: (NormalizedCoord, NormalizedCoord),
        finger0_end: (NormalizedCoord, NormalizedCoord),
        finger1_start: (NormalizedCoord, NormalizedCoord),
        finger1_end: (NormalizedCoord, NormalizedCoord),
        duration_ms: u32,
    ) -> Vec<AtomOp> {
        let steps = (duration_ms.min(MAX_GESTURE_DURATION_MS) / 10).max(1);
        let mut ops = Vec::with_capacity(usize::try_from(steps).unwrap_or(1) * 3 + 6);
        ops.push(AtomOp::PointerMove {
            x: finger0_start.0.get(),
            y: finger0_start.1.get(),
            pointer_id: 0,
        });
        ops.push(AtomOp::PointerMove {
            x: finger1_start.0.get(),
            y: finger1_start.1.get(),
            pointer_id: 1,
        });
        ops.push(AtomOp::PointerDown {
            button: PointerButton::Touch,
            pointer_id: 0,
        });
        ops.push(AtomOp::PointerDown {
            button: PointerButton::Touch,
            pointer_id: 1,
        });
        for i in 1..=steps {
            let t = i as f32 / steps as f32;
            let x0 = (finger0_start.0.get() + (finger0_end.0.get() - finger0_start.0.get()) * t)
                .clamp(0.0, 1.0);
            let y0 = (finger0_start.1.get() + (finger0_end.1.get() - finger0_start.1.get()) * t)
                .clamp(0.0, 1.0);
            let x1 = (finger1_start.0.get() + (finger1_end.0.get() - finger1_start.0.get()) * t)
                .clamp(0.0, 1.0);
            let y1 = (finger1_start.1.get() + (finger1_end.1.get() - finger1_start.1.get()) * t)
                .clamp(0.0, 1.0);
            ops.push(AtomOp::PointerMove {
                x: x0,
                y: y0,
                pointer_id: 0,
            });
            ops.push(AtomOp::PointerMove {
                x: x1,
                y: y1,
                pointer_id: 1,
            });
            ops.push(AtomOp::Sleep { ms: 10 });
        }
        ops.push(AtomOp::PointerUp {
            button: PointerButton::Touch,
            pointer_id: 1,
        });
        ops.push(AtomOp::PointerUp {
            button: PointerButton::Touch,
            pointer_id: 0,
        });
        ops
    }

    /// Presses keys in forward order and releases them in exact reverse order (LIFO).
    pub fn key_combo(keys: &[KeyCode]) -> Vec<AtomOp> {
        if keys.is_empty() {
            return Vec::new();
        }
        let mut ops = Vec::with_capacity(keys.len() * 2 + 1);
        for k in keys {
            ops.push(AtomOp::KeyDown { key: k.clone() });
        }
        ops.push(AtomOp::Sleep { ms: 20 });
        for k in keys.iter().rev() {
            ops.push(AtomOp::KeyUp { key: k.clone() });
        }
        ops
    }

    /// IME-safe clipboard paste for CJK / long text.
    pub fn paste_text(text: impl Into<String>) -> Vec<AtomOp> {
        let mut ops = vec![AtomOp::ClipboardSet { text: text.into() }];
        ops.extend(Self::key_combo(&[KeyCode::Primary, KeyCode::Char('v')]));
        ops
    }
}
