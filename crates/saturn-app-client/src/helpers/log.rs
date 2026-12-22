//! Gated dev-log macros: `trace!`/`trace_warn!` are no-ops (call-site
//! `format!` elided) unless the `dev-logs` Cargo feature is enabled.

#[doc(hidden)]
#[macro_export]
macro_rules! dev_log {
    ($level:ident, $($arg:tt)*) => {{
        #[cfg(feature = "dev-logs")]
        ::web_sys::console::$level(&::std::format!($($arg)*).into());
        // Keeps macro-only bindings from tripping `unused_variables`.
        #[cfg(not(feature = "dev-logs"))]
        let _ = ::std::format_args!($($arg)*);
    }};
}

#[macro_export]
macro_rules! trace {
    ($($arg:tt)*) => { $crate::dev_log!(log_1, $($arg)*) };
}

#[macro_export]
macro_rules! trace_warn {
    ($($arg:tt)*) => { $crate::dev_log!(warn_1, $($arg)*) };
}
