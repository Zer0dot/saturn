/// Mini-canvas camera: map translated by (`x`,`y`) then scaled by `zoom`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Camera {
    pub x: f64,
    pub y: f64,
    pub zoom: f64,
    /// Still at the fitted view; the Fit control shows only when false.
    pub fit: bool,
}

pub const MIN_ZOOM: f64 = 0.5;
pub const MAX_ZOOM: f64 = 2.;
const PAD: f64 = 14.;
/// Pan clamp: at least this much of the map stays visible.
const KEEP_VISIBLE: f64 = 48.;
pub const PAN_STEP: f64 = 32.;

/// Viewport size in CSS px; `strip` is the reserved bottom hint strip.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    pub width: f64,
    pub height: f64,
    pub strip: f64,
}

impl Camera {
    /// Centred fit, never above 1×.
    pub fn fit((left, right): (f64, f64), height: f64, view: Viewport) -> Self {
        let zoom = ((view.width - 2. * PAD) / (right - left))
            .min((view.height - view.strip - 2. * PAD) / height)
            .clamp(MIN_ZOOM, 1.);
        Self {
            x: (view.width - (left + right) * zoom) / 2.,
            y: (view.height - view.strip - height * zoom) / 2.,
            zoom,
            fit: true,
        }
    }

    pub fn clamp(mut self, map: (f64, f64), view: Viewport) -> Self {
        let (w, h) = (map.0 * self.zoom, map.1 * self.zoom);
        self.x = self.x.max(KEEP_VISIBLE - w).min(view.width - KEEP_VISIBLE);
        self.y = self.y.max(KEEP_VISIBLE - h).min(view.height - KEEP_VISIBLE);
        self
    }

    pub fn pan(self, dx: f64, dy: f64, map: (f64, f64), view: Viewport) -> Self {
        Self {
            x: self.x + dx,
            y: self.y + dy,
            fit: false,
            ..self
        }
        .clamp(map, view)
    }

    /// Zoom about a viewport point, clamped to 0.5–2.
    pub fn zoom_at(self, px: f64, py: f64, zoom: f64, map: (f64, f64), view: Viewport) -> Self {
        let z = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        Self {
            x: px - (px - self.x) * (z / self.zoom),
            y: py - (py - self.y) * (z / self.zoom),
            zoom: z,
            fit: false,
        }
        .clamp(map, view)
    }

    /// Wheel factor per event: ×0.9–×1.1.
    pub fn wheel_factor(delta_y: f64) -> f64 {
        (-delta_y * 0.01).exp().clamp(0.9, 1.1)
    }

    /// Pans just enough to bring a node box (map px) inside the padded view.
    pub fn reveal(self, rect: (f64, f64, f64, f64), view: Viewport) -> Self {
        let (l, t) = (self.x + rect.0 * self.zoom, self.y + rect.1 * self.zoom);
        let (w, h) = (rect.2 * self.zoom, rect.3 * self.zoom);
        // A fitted edge can land a few floating-point bits outside PAD.
        // This isn't a pan and must not turn a fitted camera into a manual one.
        const REVEAL_EPSILON: f64 = 1e-9;
        let shift = |lo: f64, size: f64, extent: f64| {
            if lo < PAD - REVEAL_EPSILON {
                PAD - lo
            } else if lo + size > extent - PAD + REVEAL_EPSILON {
                extent - PAD - lo - size
            } else {
                0.
            }
        };
        let (dx, dy) = (shift(l, w, view.width), shift(t, h, view.height));
        if dx == 0. && dy == 0. {
            self
        } else {
            Self {
                x: self.x + dx,
                y: self.y + dy,
                fit: false,
                ..self
            }
        }
    }
}
