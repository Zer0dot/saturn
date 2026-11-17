//! Process manager and `/c/{id}/*` router for the non-default canvases of one
//! tenant container. The registry lives in the user store, which the default
//! runtime owns; this process only reads it.

pub mod canvas;
pub mod config;
pub mod registry;
pub mod router;
