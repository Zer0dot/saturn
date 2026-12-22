use saturn_app_client::dom::by_id;

/// Revokes the blob preview URLs of removed draft attachments.
pub fn revoke_object_urls(files: &[crate::models::PendingFile]) {
    for file in files {
        if let Some(ref url) = file.preview_url {
            let _ = web_sys::Url::revoke_object_url(url);
        }
    }
}

/// Client-space point → canvas-relative offset; None if canvas isn't mounted.
pub fn client_to_canvas(client_x: f64, client_y: f64) -> Option<(f64, f64)> {
    let rect = by_id("canvas")?.get_bounding_client_rect();
    Some(canvas_relative(client_x, client_y, rect.left(), rect.top()))
}

/// Pure client→canvas offset: subtract the canvas's client-space top-left.
fn canvas_relative(client_x: f64, client_y: f64, rect_left: f64, rect_top: f64) -> (f64, f64) {
    (client_x - rect_left, client_y - rect_top)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canvas_relative_subtracts_rect_origin() {
        // rect.top corrects the toolbar inset so placement lands at cursor.
        assert_eq!(canvas_relative(120.0, 80.0, 0.0, 48.0), (120.0, 32.0));
    }

    #[test]
    fn canvas_relative_zero_rect_is_identity() {
        assert_eq!(canvas_relative(300.0, 250.0, 0.0, 0.0), (300.0, 250.0));
    }
}
