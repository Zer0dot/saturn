//! Compacting glyph: three chat chips press into a pill that tilts into the
//! ring of the same Cassini planet the working status shows.
use dioxus::prelude::*;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

const VIEW_BOX: &str = "-70 -50 140 100";

#[component]
pub(super) fn CompactingGlyph() -> Element {
    let id = use_hook(|| format!("cv-compacting-{}", NEXT_ID.fetch_add(1, Ordering::Relaxed)));
    rsx! {
        span { class: "cv-working-planet cv-compacting-glyph", aria_hidden: "true",
            svg { class: "cv-compacting-fx", view_box: VIEW_BOX, "aria-hidden": "true", "focusable": "false",
                defs {
                    radialGradient { id: "{id}-halo",
                        stop { offset: "0", stop_color: "#f0c27e", stop_opacity: ".42" }
                        stop { offset: ".55", stop_color: "#b8772a", stop_opacity: ".16" }
                        stop { offset: "1", stop_color: "#b8772a", stop_opacity: "0" }
                    }
                }
                ellipse { class: "cv-compacting-halo", rx: "62", ry: "34", fill: "url(#{id}-halo)" }
            }
            super::cassini::CassiniOrbit {}
            svg { class: "cv-compacting-fx", view_box: VIEW_BOX, "aria-hidden": "true", "focusable": "false",
                defs {
                    linearGradient { id: "{id}-far", x1: "0", y1: "0", x2: ".95", y2: ".72",
                        stop { offset: "0", stop_color: "#a98b59" }
                        stop { offset: ".57", stop_color: "#79694c" }
                        stop { offset: "1", stop_color: "#c7a571" }
                    }
                    linearGradient { id: "{id}-near", x1: "0", y1: "0", x2: ".95", y2: ".72",
                        stop { offset: "0", stop_color: "#b38f5f" }
                        stop { offset: ".5", stop_color: "#d9b67e" }
                        stop { offset: "1", stop_color: "#cca66e" }
                    }
                    linearGradient { id: "{id}-pill", x1: "0", y1: "0", x2: "1", y2: "1",
                        stop { offset: "0", stop_color: "#ffe9b8" }
                        stop { offset: ".5", stop_color: "#f1c779" }
                        stop { offset: "1", stop_color: "#c98a3a" }
                    }
                    clipPath { id: "{id}-clip", rect { x: "-38", y: "-10", width: "76", height: "20", rx: "10" } }
                }
                rect { class: "cv-compacting-chip", x: "-46", y: "-30", width: "62", height: "17", rx: "8.5",
                    fill: "url(#{id}-far)", style: "--cv-press:21.5px;--cv-delay:0s" }
                rect { class: "cv-compacting-chip", x: "-10", y: "-8.5", width: "56", height: "17", rx: "8.5",
                    fill: "url(#{id}-near)", style: "--cv-press:0px;--cv-delay:.12s" }
                rect { class: "cv-compacting-chip", x: "-46", y: "13", width: "76", height: "17", rx: "8.5",
                    fill: "url(#{id}-far)", style: "--cv-press:-21.5px;--cv-delay:.24s" }
                g { class: "cv-compacting-pill",
                    rect { x: "-38", y: "-10", width: "76", height: "20", rx: "10", fill: "url(#{id}-pill)" }
                    g { clip_path: "url(#{id}-clip)",
                        path { class: "cv-compacting-shine", d: "M-10 -12 L4 -12 L-4 12 L-18 12Z" }
                    }
                }
            }
        }
    }
}
