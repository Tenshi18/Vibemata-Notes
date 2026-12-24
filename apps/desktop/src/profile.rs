//! Opt-in timing output for finding slow steps. Run with `VIBEMATA_PROFILE=1`;
//! lines starting with `[profile]` go to stderr. Costs one check per call when off.

use std::sync::OnceLock;
use std::time::Instant;

/// GTK aborts on an invalid line index, before Rust can report a panic.
/// Print the call stack at the warning without logging any editor contents.
pub fn trace_gtk_index_errors() {
    let enabled = std::env::var_os("VIBEMATA_TRACE_GTK")
        .map_or(cfg!(debug_assertions), |value| value != "0");
    if !enabled {
        return;
    }
    gtk::glib::log_set_writer_func(|level, fields| {
        if fields.iter().any(|field| {
            field.key() == "MESSAGE" && field.value_str().is_some_and(|s| s.contains("byte index off the end"))
        }) {
            eprintln!("{}", std::backtrace::Backtrace::force_capture());
        }
        gtk::glib::log_writer_default(level, fields)
    });
}

pub fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("VIBEMATA_PROFILE").is_some_and(|value| value != "0"))
}

/// Runs `f` and, if profiling is on, prints how long it took.
pub fn time<T>(label: &str, f: impl FnOnce() -> T) -> T {
    if !enabled() {
        return f();
    }
    let start = Instant::now();
    let result = f();
    eprintln!("[profile] {label}: {:.1} ms", start.elapsed().as_secs_f64() * 1000.0);
    result
}

/// Prints a message if profiling is on.
pub fn note(message: impl FnOnce() -> String) {
    if enabled() {
        eprintln!("[profile] {}", message());
    }
}
