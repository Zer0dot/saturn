use dioxus::prelude::*;

use crate::helpers::color::workstream_color;
use crate::helpers::geometry::convex_hull;
use crate::models::{GraphState, NodePositions};

/// Convex-hull backgrounds for workstream clusters.
#[component]
pub fn WorkstreamHulls() -> Element {
    let graph = use_context::<Signal<GraphState>>();
    let positions = use_context::<Signal<NodePositions>>();
    let graph_read = graph.read();
    let positions_read = positions.read();

    let mut ws_groups: std::collections::HashMap<String, Vec<(f64, f64)>> =
        std::collections::HashMap::new();
    for node in graph_read.nodes.values() {
        if let (Some(ws), Some(xy)) = (&node.workstream, positions_read.xy(&node.id)) {
            ws_groups.entry(ws.clone()).or_default().push(xy);
        }
    }

    rsx! {
        for (ws_id, points) in ws_groups {
            {render_hull(&ws_id, &points)}
        }
    }
}

fn render_hull(ws_id: &str, points: &[(f64, f64)]) -> Element {
    if points.len() < 2 {
        return rsx! {};
    }

    let color = workstream_color(ws_id);
    let padding = 40.0;

    if points.len() == 2 {
        let cx = (points[0].0 + points[1].0) / 2.0;
        let cy = (points[0].1 + points[1].1) / 2.0;
        let dx = points[1].0 - points[0].0;
        let dy = points[1].1 - points[0].1;
        let dist = (dx * dx + dy * dy).sqrt();
        let rx = dist / 2.0 + padding;
        let ry = padding;
        let angle = dy.atan2(dx).to_degrees();

        return rsx! {
            ellipse {
                cx: "{cx}",
                cy: "{cy}",
                rx: "{rx}",
                ry: "{ry}",
                fill: "{color}",
                opacity: "0.08",
                transform: "rotate({angle}, {cx}, {cy})",
            }
        };
    }

    let hull = convex_hull(points);
    if hull.is_empty() {
        return rsx! {};
    }

    let cx: f64 = hull.iter().map(|p| p.0).sum::<f64>() / hull.len() as f64;
    let cy: f64 = hull.iter().map(|p| p.1).sum::<f64>() / hull.len() as f64;

    // Polygon pushed `padding` outward from the centroid.
    let mut path = String::new();
    for (i, &(px, py)) in hull.iter().enumerate() {
        let dx = px - cx;
        let dy = py - cy;
        let dist = (dx * dx + dy * dy).sqrt().max(1.0);
        let cmd = if i == 0 { "M" } else { " L" };
        path.push_str(&format!(
            "{cmd} {},{}",
            px + dx / dist * padding,
            py + dy / dist * padding
        ));
    }
    path.push_str(" Z");

    rsx! {
        path {
            d: "{path}",
            fill: "{color}",
            opacity: "0.08",
            stroke: "{color}",
            stroke_width: "1",
            stroke_opacity: "0.15",
        }
    }
}
