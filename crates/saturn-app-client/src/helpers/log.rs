//! Gated dev-log macros: `trace!`/`trace_warn!` are no-ops (call-site
//! `format!` elided) unless the `dev-logs` Cargo feature is enabled.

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
        // Zero-cost format_args! reference keeps macro-only bindings from
        // tripping `unused_variables`; LLVM elides the unused result.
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
