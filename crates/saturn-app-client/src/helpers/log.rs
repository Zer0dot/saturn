//! Gated dev-log macros. `trace!` and `trace_warn!` compile to no-ops unless
//! the `dev-logs` Cargo feature is enabled, so the `format!()` allocation at
//! the call site is elided too (the `$($arg:tt)*` is never expanded).
//!
//! Used for SSE wire-trace + agent-state-transition diagnostics. Enable with
//! `dx serve --features dev-logs` (or `cargo build ... --features dev-logs`).

#[cfg(feature = "dev-logs")]
#[macro_export]
macro_rules! trace {
    ($($arg:tt)*) => {{
        ::web_sys::console::log_1(&::std::format!($($arg)*).into());
    }};
}

#[cfg(not(feature = "dev-logs"))]
#[macro_export]
macro_rules! trace {
    ($($arg:tt)*) => {{
        // Reference args via `format_args!` (zero-cost — no allocation, no
        // formatting work) and discard, so call-site bindings used only by
        // the macro don't trip `unused_variables`. LLVM elides the whole
        // chain since the result is unused.
        let _ = ::std::format_args!($($arg)*);
    }};
}

#[cfg(feature = "dev-logs")]
#[macro_export]
macro_rules! trace_warn {
    ($($arg:tt)*) => {{
        ::web_sys::console::warn_1(&::std::format!($($arg)*).into());
    }};
}

#[cfg(not(feature = "dev-logs"))]
#[macro_export]
macro_rules! trace_warn {
    ($($arg:tt)*) => {{
        let _ = ::std::format_args!($($arg)*);
    }};
}
