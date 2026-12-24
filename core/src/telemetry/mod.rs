//! Telemetry layer for Dimmy.
//!
//! See `docs/dev/telemetry-plan.md` for the full design — privacy
//! principles, event taxonomy, opt-out UX, and decision log.
//!
//! This module is gated behind the `telemetry` Cargo feature. Default
//! release builds enable it; tests and dev builds without the feature
//! get a fully no-op surface so tests run offline and deterministic.
//!
//! Public API exposed to the rest of `core/src/` and the FFI:
//! - [`track`] — submit an event (best-effort, never blocks).
//! - [`set_enabled`] / [`is_enabled`] — runtime toggle.
//! - [`anonymous_id`] / [`reset_anonymous_id`] — identity management.
//! - [`has_compiled_key`] — whether a real API key was baked into
//!   the binary at build time.
//!
//! Wiring into lifecycle / transcription / onboarding events is
//! deferred to Phase 3 (see plan §10).

pub mod abort_report;
pub mod client;
pub mod crash_dump;
pub mod crash_prompt;
pub mod events;
pub mod identity;
pub mod report;
pub mod sanitize;
pub mod sentry_pipeline;
pub mod ui_stack;

pub use events::Event;
pub use report::{report, Subsystem};

/// The abort the previous launch left, held until the saved consent is
/// applied: `init` runs before the config is read, so reporting it there
/// found Sentry still off and dropped every one (since 0.7.14, when
/// crash reports became opt-in).
static PENDING_ABORT: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Initialise both pipelines. Idempotent. Call once from FFI init.
pub fn init() {
    crate::log(&format!(
        "[telemetry] init: posthog_key_compiled={}, sentry_dsn_compiled={}, analytics_enabled={}, crashes_enabled={}, anonymous_id={}",
        client::has_compiled_key(),
        sentry_pipeline::has_compiled_dsn(),
        client::is_enabled(),
        sentry_pipeline::is_enabled(),
        identity::anonymous_id(),
    ));
    sentry_pipeline::init();
    let dir = crate::config_dir_path();
    if let Some(dir) = &dir {
        crash_dump::install(dir);
    }
    if let Some(previous) = dir.and_then(|d| abort_report::install(&d)) {
        crate::log(&format!(
            "[telemetry] previous launch ended in a {previous}"
        ));
        if let Ok(mut slot) = PENDING_ABORT.lock() {
            *slot = Some(previous);
        }
    }
}

/// Submit an event to the analytics pipeline. Best-effort: never
/// blocks the caller, never panics, never logs at the user-facing
/// level. Drops silently if disabled, no API key, or no tokio runtime.
pub fn track(event: Event) {
    if let Some((subsystem, kind, engine)) = report::failure_of(&event) {
        report(subsystem, &kind, engine, &report::failure_detail(&event));
    }
    client::track(event);
}

/// Set the runtime enabled flag. Driven by the user's settings
/// toggle. Persists across calls within a process; persistence to
/// disk is the caller's concern (it lives in `config.json`).
pub fn set_enabled(enabled: bool) {
    client::set_enabled(enabled);
}

/// Turn both pipelines on only for an explicit "yes". Not asked yet
/// (`None`) and "no" both mean off.
pub fn apply_consent(analytics: Option<bool>, crash_reports: Option<bool>) {
    let (a, c) = consent_flags(analytics, crash_reports);
    set_enabled(a);
    set_crash_enabled(c);
    let previous = PENDING_ABORT.lock().ok().and_then(|mut slot| slot.take());
    crash_prompt::on_launch(previous, crash_dump::collect(), c);
}

fn consent_flags(analytics: Option<bool>, crash_reports: Option<bool>) -> (bool, bool) {
    (analytics == Some(true), crash_reports == Some(true))
}

/// Read the current runtime enabled flag.
pub fn is_enabled() -> bool {
    client::is_enabled()
}

/// Return the anonymous identifier for this installation. Generated
/// + persisted on first call. Stable across process restarts.
pub fn anonymous_id() -> &'static str {
    identity::anonymous_id()
}

/// Forget the persisted anonymous ID. The next process launch will
/// generate a fresh one. The current process keeps using the cached
/// value until it exits — the UI must surface "Restart Dimmy to
/// apply".
pub fn reset_anonymous_id() {
    identity::reset();
}

/// True when a non-empty PostHog key was compiled into this binary.
/// Used by the FFI status endpoint and by diagnostics. Never returns
/// the key itself.
pub fn has_compiled_key() -> bool {
    client::has_compiled_key()
}

// ── Sentry crash + feedback pipeline ──────────────────────────────────

/// Set the runtime enabled flag for crash reporting. Independent of
/// the analytics toggle.
pub fn set_crash_enabled(enabled: bool) {
    sentry_pipeline::set_enabled(enabled);
}

/// Read the current crash-reporting enabled flag.
pub fn is_crash_enabled() -> bool {
    sentry_pipeline::is_enabled()
}

/// True when a non-empty Sentry DSN was compiled in.
pub fn has_compiled_dsn() -> bool {
    sentry_pipeline::has_compiled_dsn()
}

/// Capture an exception the host UI caught. See
/// `sentry_pipeline::capture_host_exception`.
pub fn capture_host_exception(
    host: &str,
    source: &str,
    exception_type: &str,
    frames: &str,
    fatal: bool,
) -> i32 {
    sentry_pipeline::capture_host_exception(host, source, exception_type, frames, fatal)
}

/// Report a UI thread that stopped answering. See
/// `sentry_pipeline::capture_ui_hang`.
pub fn capture_ui_hang(host: &str) -> i32 {
    sentry_pipeline::capture_ui_hang(host)
}

/// Block until queued crash reports are sent (2 s cap). Call this from
/// the panic hook — see `sentry_pipeline::flush_pending`.
pub fn flush_pending() -> bool {
    sentry_pipeline::flush_pending()
}

/// Capture user-submitted feedback. `kind` is `bug` / `feature` /
/// `general`. `email` is optional, only included if the user typed it.
/// Returns a status the UI surfaces truthfully: `1` enqueued · `-2`
/// telemetry disabled by user · `-3` no DSN compiled in (dev build).
pub fn capture_feedback(kind: &str, message: &str, email: Option<&str>) -> i32 {
    sentry_pipeline::capture_feedback(kind, message, email)
}

#[cfg(test)]
mod tests {
    use super::{apply_consent, consent_flags, PENDING_ABORT};

    #[test]
    #[serial_test::serial(crash_prompt)]
    fn a_pending_abort_is_handled_once_consent_is_known() {
        *PENDING_ABORT.lock().unwrap() = Some("native abort".into());
        apply_consent(None, None);
        assert!(PENDING_ABORT.lock().unwrap().is_none());
        assert_eq!(
            super::crash_prompt::resolve(false),
            0,
            "kept for the prompt"
        );
    }

    #[test]
    fn nothing_is_sent_before_an_answer() {
        assert_eq!(consent_flags(None, None), (false, false));
    }

    #[test]
    fn only_an_explicit_yes_turns_a_pipeline_on() {
        assert_eq!(consent_flags(Some(true), Some(false)), (true, false));
        assert_eq!(consent_flags(Some(false), Some(true)), (false, true));
        assert_eq!(consent_flags(Some(false), None), (false, false));
    }
}
