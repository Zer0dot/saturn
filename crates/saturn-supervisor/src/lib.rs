//! Process manager and `/c/{id}/*` router for the non-default canvases of one
//! tenant container. The default runtime owns retirement intent in the user
//! store; the supervisor records completion only after durable quarantine.

pub mod canvas;
pub mod config;
#[cfg(target_os = "linux")]
pub mod keeper;
pub mod registry;
mod retirement;
pub mod router;
