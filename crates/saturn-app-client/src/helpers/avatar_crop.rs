//! Pure geometry for the avatar crop modal. All display math is in CSS px
//! with the cutout-circle center as origin; `(ox, oy)` is the image top-left
//! relative to that center. `zoom` is dimensionless: 1 = minimum "cover"
//! (short image side spans the circle diameter). The persisted transform is
//! image-space (`crop_rect`), so it restores independent of circle radius.

pub const MIN_ZOOM: f64 = 1.0;
pub const MAX_ZOOM: f64 = 6.0;
/// Baked avatar bitmap side (px).
pub const BAKE_SIZE: u32 = 512;

/// CSS px per image px.
pub fn scale(w: f64, h: f64, r: f64, zoom: f64) -> f64 {
    zoom * 2.0 * r / w.min(h)
}

/// Clamp so the circle stays fully inside the image. Ranges are non-empty
/// for zoom >= 1 since `s * min(w, h) = zoom * 2r >= 2r`.
pub fn clamp_offset(ox: f64, oy: f64, w: f64, h: f64, r: f64, zoom: f64) -> (f64, f64) {
    let s = scale(w, h, r, zoom);
    (ox.clamp(r - w * s, -r), oy.clamp(r - h * s, -r))
}

/// Re-derive the offset for a zoom change, keeping the image point under the
/// circle center fixed (that point is `-o / s`; scaling `o` by the zoom ratio
/// preserves it). Shared by wheel and slider.
pub fn zoom_offset(
    ox: f64,
    oy: f64,
    old_zoom: f64,
    new_zoom: f64,
    w: f64,
    h: f64,
    r: f64,
) -> (f64, f64) {
    let k = new_zoom / old_zoom;
    clamp_offset(ox * k, oy * k, w, h, r, new_zoom)
}

/// Image-space crop square `(x, y, side)`. `side = min(w, h) / zoom` —
/// radius-independent, which is what makes the stored transform portable.
pub fn crop_rect(ox: f64, oy: f64, w: f64, h: f64, r: f64, zoom: f64) -> (f64, f64, f64) {
    let s = scale(w, h, r, zoom);
    ((-ox - r) / s, (-oy - r) / s, 2.0 * r / s)
}

/// Inverse of `crop_rect`: display offset restoring a stored crop.
pub fn offset_from_transform(x: f64, y: f64, w: f64, h: f64, r: f64, zoom: f64) -> (f64, f64) {
    let s = scale(w, h, r, zoom);
    clamp_offset(-x * s - r, -y * s - r, w, h, r, zoom)
}

/// Centered cover position at zoom 1.
pub fn default_offset(w: f64, h: f64, r: f64) -> (f64, f64) {
    let s = scale(w, h, r, MIN_ZOOM);
    (-(w * s) / 2.0, -(h * s) / 2.0)
}

/// Initials-circle fallback: first char of the title, uppercased.
pub fn initial_for(title: &str) -> String {
    title
        .trim()
        .chars()
        .next()
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "?".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const R: f64 = 150.0;

    #[test]
    fn cover_zoom_spans_short_axis() {
        // Landscape: height is the short side.
        assert!((scale(800.0, 400.0, R, 1.0) * 400.0 - 2.0 * R).abs() < 1e-9);
        // Portrait: width is the short side.
        assert!((scale(300.0, 900.0, R, 1.0) * 300.0 - 2.0 * R).abs() < 1e-9);
    }

    #[test]
    fn clamp_pins_short_axis_at_cover() {
        // At cover zoom the short axis exactly spans the circle: its offset
        // range collapses to the single value -r.
        let (_, oy) = clamp_offset(0.0, 500.0, 800.0, 400.0, R, 1.0);
        assert!((oy - (-R)).abs() < 1e-9);
        let (_, oy) = clamp_offset(0.0, -500.0, 800.0, 400.0, R, 1.0);
        assert!((oy - (-R)).abs() < 1e-9);
    }

    #[test]
    fn zoom_about_center_keeps_center_point() {
        let (w, h) = (800.0, 600.0);
        let (ox, oy) = clamp_offset(-320.0, -260.0, w, h, R, 2.0);
        let s_old = scale(w, h, R, 2.0);
        let p = (-ox / s_old, -oy / s_old);
        let (nx, ny) = zoom_offset(ox, oy, 2.0, 3.0, w, h, R);
        let s_new = scale(w, h, R, 3.0);
        assert!((-nx / s_new - p.0).abs() < 1e-9);
        assert!((-ny / s_new - p.1).abs() < 1e-9);
    }

    #[test]
    fn crop_rect_stays_inside_image_after_clamp() {
        let (w, h) = (1024.0, 768.0);
        for zoom in [1.0, 1.7, 3.0, 6.0] {
            for raw in [(-9999.0, -9999.0), (9999.0, 9999.0), (-400.0, -300.0)] {
                let (ox, oy) = clamp_offset(raw.0, raw.1, w, h, R, zoom);
                let (x, y, side) = crop_rect(ox, oy, w, h, R, zoom);
                assert!(x >= -1e-9 && y >= -1e-9, "zoom {zoom} raw {raw:?}");
                assert!(x + side <= w + 1e-9, "zoom {zoom} raw {raw:?}");
                assert!(y + side <= h + 1e-9, "zoom {zoom} raw {raw:?}");
            }
        }
    }

    #[test]
    fn transform_round_trip() {
        let (w, h) = (800.0, 600.0);
        let zoom = 2.5;
        let (ox, oy) = clamp_offset(-333.0, -287.0, w, h, R, zoom);
        let (x, y, _) = crop_rect(ox, oy, w, h, R, zoom);
        let (rx, ry) = offset_from_transform(x, y, w, h, R, zoom);
        assert!((rx - ox).abs() < 1e-9);
        assert!((ry - oy).abs() < 1e-9);
    }

    #[test]
    fn crop_is_radius_independent() {
        // Same stored {x, y, zoom} re-derives the same image-space crop at a
        // different modal circle radius.
        let (w, h) = (800.0, 600.0);
        let zoom = 2.0;
        let (ox, oy) = clamp_offset(-300.0, -280.0, w, h, R, zoom);
        let (x, y, side) = crop_rect(ox, oy, w, h, R, zoom);
        let r2 = 100.0;
        let (ox2, oy2) = offset_from_transform(x, y, w, h, r2, zoom);
        let (x2, y2, side2) = crop_rect(ox2, oy2, w, h, r2, zoom);
        assert!((x2 - x).abs() < 1e-9);
        assert!((y2 - y).abs() < 1e-9);
        assert!((side2 - side).abs() < 1e-9);
    }

    #[test]
    fn default_offset_is_centered_and_valid() {
        let (w, h) = (800.0, 600.0);
        let (ox, oy) = default_offset(w, h, R);
        let s = scale(w, h, R, MIN_ZOOM);
        // Image center sits on the circle center.
        assert!((ox + w * s / 2.0).abs() < 1e-9);
        assert!((oy + h * s / 2.0).abs() < 1e-9);
        // And it's already clamp-stable.
        let (cx, cy) = clamp_offset(ox, oy, w, h, R, MIN_ZOOM);
        assert!((cx - ox).abs() < 1e-9 && (cy - oy).abs() < 1e-9);
    }

    #[test]
    fn initial_multibyte_and_empty() {
        assert_eq!(initial_for("agent zero"), "A");
        assert_eq!(initial_for("émile"), "É");
        assert_eq!(initial_for("  "), "?");
        assert_eq!(initial_for(""), "?");
    }
}
