//! `WatcherRuntime` end to end: each tick spawns real `sh` polls whose
//! outcomes land on the integration row and in the target's inbox.

mod credentials;
mod delivery;
mod errors;
mod polling;
