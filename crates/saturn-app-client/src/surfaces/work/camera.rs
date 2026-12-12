use super::MapLayout;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Camera {
    /// World point at the centre of the viewport, independent of dock size.
    pub x: f64,
    pub y: f64,
    pub zoom: f64,
}

pub const PAN_STEP: f64 = 32.;

#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Viewport {
    pub width: f64,
    pub height: f64,
}

#[derive(Clone, Copy, Debug)]
pub struct Bounds {
    x: (f64, f64),
    y: (f64, f64),
}

impl MapLayout {
    pub fn bounds(&self) -> Bounds {
        let (x, y) = self.nodes.first().map(|n| (n.x, n.y)).unwrap_or_default();
        let mut bounds = Bounds {
            x: (x, x),
            y: (y, y),
        };
        for node in &self.nodes {
            bounds.x = (bounds.x.0.min(node.x), bounds.x.1.max(node.x));
            bounds.y = (bounds.y.0.min(node.y), bounds.y.1.max(node.y));
        }
        bounds
    }
}

impl Camera {
    pub fn fit(map: Bounds, view: Viewport) -> Self {
        let ((l, r), (t, b)) = (map.x, map.y);
        let zoom = ((view.width - 10.) / (r - l + 114.))
            .min((view.height - 10.) / (b - t + 84.))
            .clamp(0.001, 1.25);
        Self {
            x: (l + r) / 2.,
            y: (t + b) / 2.,
            zoom,
        }
    }

    pub fn origin(self, view: Viewport) -> (f64, f64) {
        (
            view.width / 2. - self.x * self.zoom,
            view.height / 2. - self.y * self.zoom,
        )
    }

    fn clamp(mut self, map: Bounds, view: Viewport) -> Self {
        let limit = |p: f64, (lo, hi): (f64, f64), extent: f64| {
            let pad = (extent / 2. - 32.).max(0.) / self.zoom;
            p.clamp(lo - pad, hi + pad)
        };
        self.x = limit(self.x, map.x, view.width);
        self.y = limit(self.y, map.y, view.height);
        self
    }

    pub fn pan(self, dx: f64, dy: f64, map: Bounds, view: Viewport) -> Self {
        Self {
            x: self.x - dx / self.zoom,
            y: self.y - dy / self.zoom,
            ..self
        }
        .clamp(map, view)
    }

    pub fn zoom_at(self, px: f64, py: f64, zoom: f64, map: Bounds, view: Viewport) -> Self {
        let zoom = zoom.clamp(Self::fit(map, view).zoom.min(0.05), 3.);
        let delta = self.zoom.recip() - zoom.recip();
        Self {
            x: self.x + (px - view.width / 2.) * delta,
            y: self.y + (py - view.height / 2.) * delta,
            zoom,
        }
        .clamp(map, view)
    }

    pub fn wheel_factor(delta_y: f64) -> f64 {
        (-delta_y * 0.01).exp().clamp(0.9, 1.1)
    }

    pub fn reveal(self, x: f64, y: f64, view: Viewport) -> Self {
        let shift = |p: f64, centre: f64, extent: f64, pad: f64| {
            let margin = (extent / 2. - pad).max(0.) / self.zoom;
            centre.clamp(p - margin, p + margin)
        };
        Self {
            x: shift(x, self.x, view.width, 40.),
            y: shift(y, self.y, view.height, 26.),
            ..self
        }
    }
}
