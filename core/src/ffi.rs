//! C-compatible FFI layer for native UI frontends.
//!
//! Exposes the Dimmy Rust core as a shared library (cdylib) that can be called
//! from Swift (macOS), C# (Windows), or Rust/GTK4 (Linux).
//!
//! All functions use C-compatible types: `*const c_char`, `*mut c_char`, `c_int`, `c_float`.
//! JSON strings are used for complex data exchange (config, device lists, events).

use std::ffi::{c_char, c_float, c_int, CStr, CString};
use std::sync::{Arc, Mutex, OnceLock};

use crate::audio::AudioCommand;
use crate::keystore::KeyStore;
use crate::provider::{KeyringScope, Provider};
use crate::{load_config_file, log, save_config_file, save_key_with_store, AppState};

// ── Global state ────────────────────────────────────────────────────

static GLOBAL_STATE: OnceLock<AppState> = OnceLock::new();
static EVENT_CALLBACK: Mutex<Option<extern "C" fn(*const c_char)>> = Mutex::new(None);

/// Holds the active realtime chunked transcriber while a recording is
/// in progress with `chunk_streaming_enabled && backend == parakeet`.
/// Taken out by `dimmy_stop_recording` to drain the final cumulative.
static CHUNKED: Mutex<Option<crate::chunked_stt::ChunkedTranscriber>> = Mutex::new(None);

/// Active realtime streaming dictation session (Deepgram WebSocket), if any.
/// Mutually exclusive with CHUNKED — when `streaming_dictation` is on and a
/// Deepgram key is present, this engine takes over the dictation capture
/// path. Taken out by `dimmy_stop_recording` to drain the final transcript,
/// same contract as CHUNKED.
static STREAMING: Mutex<Option<ActiveStreamer>> = Mutex::new(None);

/// One number per dictation. A live-text callback carries the number of the
/// dictation that started it and drops its text once that is no longer the
/// current one: a streamer left running (cancelled, replaced) must never
/// type into the user's document. Every word came out three times after two
/// cancelled sessions had left their Nemotron streamers reading the mic
/// (2026-11-07).
static DICTATION_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn dictation_is_current(gen: u64) -> bool {
    DICTATION_GEN.load(std::sync::atomic::Ordering::SeqCst) == gen
}

/// Stop a streamer off the caller thread (it joins its worker and flushes
/// the tail); its text is discarded, and any it still emits is dropped by
/// the generation check.
fn retire_streamer() {
    if let Some(old) = STREAMING.lock().ok().and_then(|mut slot| slot.take()) {
        log(&format!(
            "[Stream] retiring a leftover {} streamer",
            old.label()
        ));
        // On the caller thread on purpose: done in the background it went
        // on emitting after the caller had moved on.
        let _ = old.stop();
    }
}

/// The realtime cloud engine owning the current dictation.
///
/// One slot, not one static per engine: the two are mutually exclusive by
/// construction, and a single slot makes that impossible to get wrong in the
/// stop path (which must drain exactly the engine that was started).
enum ActiveStreamer {
    Deepgram(crate::deepgram_stream::DeepgramStreamer),
    OpenAi(crate::openai_stream::OpenAiStreamer),
    /// The one local engine that streams for real (no chunks). Lives in this
    /// slot, not in CHUNKED, because it has the same contract as the cloud
    /// streamers: its text is the dictation, and stop drains it.
    Nemotron(crate::nemotron::Streamer),
}

impl ActiveStreamer {
    fn stop(self) -> String {
        match self {
            Self::Deepgram(s) => s.stop(),
            Self::OpenAi(s) => s.stop(),
            Self::Nemotron(s) => s.stop(),
        }
    }

    /// Engine name for the log line and the `stt_chunk` envelope.
    fn label(&self) -> &'static str {
        match self {
            Self::Deepgram(_) => "deepgram",
            Self::OpenAi(_) => "openai",
            Self::Nemotron(_) => "nemotron",
        }
    }
}

/// Which model a realtime OpenAI session should run.
///
/// Deliberately NOT the model picked in the STT dropdown. That choice governs
/// BATCH transcription — quality and cost per minute of a finished recording.
/// A realtime socket is a different job with exactly one right answer, and
/// passing the batch pick through was a design mistake that cost an evening:
/// `gpt-transcribe` opens a session the server happily accepts, then creates
/// turns whose `transcript` is `null` forever, because it is not the model
/// that transcribes incrementally (observed live 2026-08-04, confirmed from
/// the `conversation.item.done` payload shape).
///
/// Only an explicitly live model is honoured; everything else resolves to the
/// one built for this endpoint. Pure for unit testing.
fn realtime_model_for(configured: &str) -> String {
    let m = configured.trim();
    if m.to_ascii_lowercase().starts_with("gpt-live-") {
        m.to_string()
    } else {
        "gpt-live-transcribe".to_string()
    }
}

/// Which dictation engine produced the current recording, for the
/// `transcription.completed` telemetry `engine` prop. Set in start_recording,
/// read at the stop emit (where the streaming/chunked locals are out of scope).
static DICTATION_ENGINE: Mutex<&'static str> = Mutex::new("batch");

/// Wall-clock instant the current dictation recording started. Set in
/// `dimmy_start_recording`, read + cleared in `dimmy_stop_recording` to
/// compute the capture-ratio invariant (captured audio seconds vs elapsed
/// recording seconds). Catches the class where the capture path silently
/// drops audio (BUG A — the Mix AEC ring dropped ~60 %). See known-bugs.md.
static RECORDING_STARTED_AT: Mutex<Option<std::time::Instant>> = Mutex::new(None);

/// Active meeting-mode session, if any. Independent of CHUNKED — the
/// meeting flow runs its own audio capture (started via
/// `dimmy_meeting_start`, NOT via the dictation hotkey).
static MEETING: Mutex<Option<crate::meeting::MeetingSession>> = Mutex::new(None);

/// The Gemini CLI's own message from the last ping. Kept here rather than
/// squeezed into the integer return because quota errors are the one
/// failure the user can actually do something about, and a number does
/// not say "you have used your 1000 requests for today".
static GEMINI_LAST_ERROR: Mutex<String> = Mutex::new(String::new());

/// The local backend that can actually run, given what is on disk.
///
/// Wraps the pure decision in `transcribe::resolve_local_backend` with the
/// disk checks, and tells the host when the answer is not what the user
/// picked so it can say so rather than quietly using a different engine.
/// History needs a language label; auto-detect is an empty language,
/// which `HistoryStore::save` rejects with an assert.
fn history_language(language: &str) -> &str {
    if language.trim().is_empty() {
        "auto"
    } else {
        language
    }
}

pub(crate) fn effective_local_backend(selected: &str) -> &'static str {
    let whisper_model = state()
        .local_model
        .lock()
        .map(|m| m.clone())
        .unwrap_or_default();
    let choice = crate::transcribe::resolve_local_backend(
        selected,
        crate::transcribe::EnginesReady {
            parakeet: crate::parakeet::active_bundle_present(),
            qwen: crate::qwen_asr::bundle_present(&qwen_asr_variant()),
            whistle: crate::whistle::bundle_present(),
            nemotron: crate::nemotron::bundle_present(),
            whisper: !whisper_model.is_empty() && crate::local_stt::model_exists(&whisper_model),
        },
    );
    if choice.fell_back {
        log(&format!(
            "[LocalSTT] '{}' has no model on disk — using whisper instead",
            selected
        ));
        emit_event(
            "stt_backend_fallback",
            &serde_json::json!({ "requested": selected, "used": choice.backend }).to_string(),
        );
    }
    choice.backend
}

/// The selected Qwen3-ASR variant, or the catalog default. Four call
/// sites read it -- dictation batch, dictation chunked, file load and
/// meeting re-transcribe -- and they must not disagree.
pub(crate) fn qwen_asr_variant() -> String {
    state()
        .qwen_asr_model
        .lock()
        .map(|m| m.clone())
        .unwrap_or_else(|_| crate::qwen_asr::DEFAULT_MODEL.to_string())
}

/// The custom dictionary, which Whistle takes as keywords and Nemotron as
/// a word boost.
pub(crate) fn dictionary_keywords() -> Vec<String> {
    state()
        .user_dict
        .lock()
        .map(|d| d.clone())
        .unwrap_or_default()
}

fn state() -> &'static AppState {
    GLOBAL_STATE
        .get()
        .expect("dimmy_init() must be called before any other function")
}

pub(crate) fn is_initialized() -> bool {
    GLOBAL_STATE.get().is_some()
}

/// What `dimmy-setup` runs instead of `dimmy_init`: config and keystore,
/// nothing else. No audio thread, no hotkeys, no telemetry, no history
/// database, no key migration (a migration is a write, and most setup
/// commands only read). Idempotent, so a host that calls the CLI twice in
/// one process gets the state of the first call.
pub fn init_headless() {
    if GLOBAL_STATE.get().is_some() {
        return;
    }
    let file_cfg = load_config_file();
    let use_kr = file_cfg.use_keyring;
    let key_store = KeyStore::new();
    let stt_provider = Provider::from_url(&file_cfg.api_url);
    let llm_provider = Provider::from_url(&file_cfg.llm_api_url);
    let stored_key = load_key_any_scope(
        &key_store,
        stt_provider,
        KeyringScope::Stt(stt_provider),
        use_kr,
    );
    let stored_llm_key = load_key_any_scope(
        &key_store,
        llm_provider,
        KeyringScope::Llm(llm_provider),
        use_kr,
    );
    let st = AppState::from_config(file_cfg, key_store, stored_key, stored_llm_key, true);
    let _ = GLOBAL_STATE.set(st);
    assert!(
        GLOBAL_STATE.get().is_some(),
        "headless init must set the state"
    );
}

/// The keystore and the keyring flag, for `dimmy-setup`. Never hands out a
/// key: callers ask the store, they do not copy it.
pub(crate) fn with_key_store<R>(f: impl FnOnce(&KeyStore, bool) -> R) -> R {
    let st = state();
    let use_kr = st.use_keyring.lock().map(|k| *k).unwrap_or(false);
    f(&st.key_store, use_kr)
}

/// Non-panicking variant for host POLLERS (amplitude, recording state):
/// UI timers can legitimately fire before `dimmy_init` completes, and a
/// safe default beats aborting the whole process over a harmless early
/// poll (release builds are panic=abort). Every other entry point keeps
/// `state()`'s hard precondition — init-before-use is the host contract.
fn try_state() -> Option<&'static AppState> {
    GLOBAL_STATE.get()
}

/// Emit an event to the native UI via the registered callback.
/// Called from within Rust core instead of `app_handle.emit()`.
pub fn emit_event(event_name: &str, payload_json: &str) {
    if let Ok(guard) = EVENT_CALLBACK.lock() {
        if let Some(cb) = *guard {
            let json = format!(r#"{{"event":"{}","payload":{}}}"#, event_name, payload_json);
            if let Ok(cstr) = CString::new(json) {
                cb(cstr.as_ptr());
            }
        }
    }
}

/// Emit a `meeting_state` event with the current (active, paused) flags
/// so the native UI doesn't have to poll `dimmy_meeting_is_active` /
/// `dimmy_meeting_is_paused` to mirror state in the pill / taskbar.
///
/// Pattern: every meeting state transition (start / stop / pause /
/// resume) calls this exactly once. UIs subscribe via
/// `dimmy_set_event_callback` and update their view state on the
/// envelope, NOT on a `DispatcherTimer` / `NSTimer` polling loop. See
/// CLAUDE.md "No FFI-state polling rule".
fn emit_meeting_state_event(active: bool, paused: bool) {
    let payload = format!(r#"{{"active":{},"paused":{}}}"#, active, paused);
    emit_event("meeting_state", &payload);
}

// ── Helper: write string into caller-provided buffer ────────────────

/// Is a key for `provider` saved under ANY of the dispatch-relevant
/// scopes (STT, LLM, Recap)? Used by the `has_*_key` config flags so
/// the UI's "Connected" indicator is consistent with the dispatcher's
/// cross-scope fallback (see `dimmy_process_with_llm` and the STT
/// fallback in `dimmy_init_inner`). Returns true if any of the three
/// scopes the provider supports has a non-empty key.
pub(crate) fn has_any_scope_key(
    store: &crate::keystore::KeyStore,
    provider: Provider,
    use_kr: bool,
) -> bool {
    if provider.supports_stt() && store.has_key(KeyringScope::Stt(provider), use_kr) {
        return true;
    }
    if provider.default_llm_url().is_some() {
        if store.has_key(KeyringScope::Llm(provider), use_kr) {
            return true;
        }
        if store.has_key(KeyringScope::Recap(provider), use_kr) {
            return true;
        }
    }
    false
}

/// Try to load a key for `provider` from the dispatch-relevant scopes
/// in priority order: first `primary`, then the other two as fallback.
/// Returns the first non-empty key. Mirrors the cross-scope semantics of
/// `has_any_scope_key` for the runtime path so a user with a key saved
/// in only LLM scope can still drive STT (and vice versa). Unsupported
/// scopes (e.g. LLM-scope for Deepgram) are silently skipped.
fn load_key_any_scope(
    store: &crate::keystore::KeyStore,
    provider: Provider,
    primary: KeyringScope,
    use_kr: bool,
) -> Option<String> {
    let try_load = |scope: KeyringScope| -> Option<String> {
        crate::load_key_with_store(store, scope, use_kr).filter(|s| !s.is_empty())
    };
    if let Some(k) = try_load(primary) {
        return Some(k);
    }
    let llm_capable = provider.default_llm_url().is_some();
    let stt_capable = provider.supports_stt();
    let scopes = [
        if stt_capable {
            Some(KeyringScope::Stt(provider))
        } else {
            None
        },
        if llm_capable {
            Some(KeyringScope::Llm(provider))
        } else {
            None
        },
        if llm_capable {
            Some(KeyringScope::Recap(provider))
        } else {
            None
        },
    ];
    for scope in scopes.into_iter().flatten() {
        if scope == primary {
            continue;
        }
        if let Some(k) = try_load(scope) {
            return Some(k);
        }
    }
    None
}

fn write_to_buf(s: &str, buf: *mut c_char, buf_len: c_int) -> c_int {
    if buf.is_null() || buf_len <= 0 {
        return -1;
    }
    let bytes = s.as_bytes();
    let max = (buf_len - 1) as usize; // leave room for null terminator
    let mut copy_len = bytes.len().min(max);
    while !s.is_char_boundary(copy_len) {
        copy_len -= 1;
    }

    // Negative space: copy_len must fit within buffer (excluding null terminator)
    assert!(
        copy_len < buf_len as usize,
        "copy_len {} must be < buf_len {}",
        copy_len,
        buf_len
    );

    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf as *mut u8, copy_len);
        *buf.add(copy_len) = 0; // null terminator
    }

    // Postcondition: returned length matches what we wrote
    assert!(copy_len as c_int >= 0, "copy_len must be non-negative");
    copy_len as c_int
}

/// Pick the canonical transcript from the live streaming/chunked workers.
/// A non-empty result from either is authoritative (its segments were
/// already typed live). An empty result means the live session FAILED
/// (WS dropped, auth error, mid-recording network blip) and the caller
/// must fall back to a batch pass on the still-intact buffered audio —
/// returning `None` here signals exactly that. Streaming wins over chunked
/// when both are present (they never both run, but the ordering is fixed
/// for determinism). Extracted so the work-loss guard has a regression
/// test: an empty live result must never beat the batch retry.
fn resolve_live_final(streaming: Option<String>, chunked: Option<String>) -> Option<String> {
    streaming
        .filter(|c| !c.trim().is_empty())
        .or_else(|| chunked.filter(|c| !c.trim().is_empty()))
}

/// `resolve_live_final`, unless the realtime socket failed mid-dictation:
/// its text ends where the socket died, so it is dropped and the stop
/// transcribes the whole buffer (None here means batch).
fn live_final_to_keep(
    streaming: Option<String>,
    chunked: Option<String>,
    stream_failed: bool,
) -> Option<String> {
    if stream_failed {
        chunked.filter(|c| !c.trim().is_empty())
    } else {
        resolve_live_final(streaming, chunked)
    }
}

/// Write 16 kHz mono int16 WAV. Used by the history-audio retention
/// path. Clamps + scales f32 [-1.0, 1.0] to i16 range with int16
/// saturation so peaking samples don't wrap around. Returns the
/// resulting file size on success.
fn write_pcm_as_wav_16k_mono_int16(
    path: &std::path::Path,
    samples_16k: &[f32],
) -> Result<i64, String> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 16_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec)
        .map_err(|e| format!("hound create {:?}: {}", path, e))?;
    for &s in samples_16k {
        // Clamp before scaling to avoid wraparound when the source
        // had >|1.0| amplitude (rare with AGC but possible without).
        let clamped = s.clamp(-1.0, 1.0);
        let i = (clamped * i16::MAX as f32) as i16;
        writer
            .write_sample(i)
            .map_err(|e| format!("hound write_sample: {e}"))?;
    }
    writer
        .finalize()
        .map_err(|e| format!("hound finalize: {e}"))?;
    let size = std::fs::metadata(path).map(|m| m.len() as i64).unwrap_or(0);
    Ok(size)
}

// ── Lifecycle ───────────────────────────────────────────────────────

/// Initialize the Dimmy core. Must be called once before any other function.
/// Returns 0 on success, -1 on error.
/// Session start timestamp, set on first dimmy_init call. Used to
/// compute the duration in app.session_ended.
static SESSION_START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

/// Counter of successful transcriptions in this session. Incremented
/// from the success branch of dimmy_stop_recording. Read on shutdown.
static TRANSCRIBE_COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Best-effort early-init trace writer. Used to debug crashes that occur
/// before `crate::log` is reachable (e.g., panics during dimmy_init prior
/// to the first `log()` call). Writes to %TEMP%\dimmy_init_trace.log on
/// Windows, $TMPDIR/dimmy_init_trace.log elsewhere. Never panics — every
/// failure mode silently no-ops, so this can be safely invoked from
/// inside a panic hook or from a not-yet-initialised context.
fn write_init_trace(msg: &str) {
    use std::io::Write;
    let path = std::env::temp_dir().join("dimmy_init_trace.log");
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
        let _ = writeln!(f, "[{}] {}", ts, msg);
    }
}

/// Inner body of dimmy_init. Split out so the public extern "C" wrapper
/// can run it inside `catch_unwind` and convert any panic into a clean
/// -1 return value. With `panic = unwind` (the default release profile)
/// a panic that escapes an `extern "C"` boundary is forced to abort via
/// __fastfail; catching it here keeps the host process alive and lets
/// the caller surface a normal error to the user.
fn dimmy_init_inner() -> c_int {
    let init_start = std::time::Instant::now();
    let _ = SESSION_START.set(init_start);
    write_init_trace("P1: SESSION_START set");

    // Set up panic hook with backtrace. NB: must NOT use eprintln!/println!
    // — see crate::log for why (Velopack-launched windowed app has no
    // stderr handle and eprintln panics, which inside a panic hook
    // recurses straight into __fastfail).
    std::panic::set_hook(Box::new(|info| {
        let bt = std::backtrace::Backtrace::force_capture();
        let msg = format!("PANIC: {}\nBacktrace:\n{}", info, bt);
        // Always best-effort; never panic from the hook.
        write_init_trace(&msg);
        if let Some(path) = crate::log_path() {
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
            {
                use std::io::Write;
                let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
                let _ = writeln!(f, "[{}] {}", ts, msg);
            }
        }
        // Sentry's panic integration chains AHEAD of this hook (it takes
        // the previous hook at init and calls it after capturing), so by
        // now the event is queued on an async transport. If this panic is
        // about to cross an `extern "C"` boundary the process aborts
        // within microseconds and that queue is never drained — which is
        // why issue RUST-Q only ever showed Rust's secondary "panic in a
        // function that cannot unwind" and never the assertion that
        // actually failed. Blocking here is what gets the real message
        // out. Best-effort: a timeout returns false and we carry on
        // dying.
        let _ = crate::telemetry::flush_pending();
    }));
    write_init_trace("P2: panic hook installed");

    log("=== Dimmy FFI starting ===");
    write_init_trace("P3: first log line written");

    // Tells `dimmy-setup` the app is running, so it refuses to write the
    // config under us. Never fatal: a second instance is stopped elsewhere.
    if let Err(e) = crate::setup::hold_app_lock() {
        log(&format!("[Setup] app lock not taken: {}", e));
    }

    // Initialise telemetry (Sentry crash + error pipeline). No-op when
    // the build did not embed a DSN, or when telemetry-sentry feature
    // is disabled. Must be after the panic hook above so Sentry's
    // own panic integration nests cleanly.
    crate::telemetry::init();
    write_init_trace("P4: telemetry init returned");
    #[cfg(debug_assertions)]
    crate::telemetry::crash_dump::crash_on_request();

    // Load config
    let file_cfg = load_config_file();
    crate::telemetry::apply_consent(file_cfg.analytics_consent, file_cfg.crash_reports_consent);
    let use_kr = file_cfg.use_keyring;
    let key_store = KeyStore::new();

    // Migrate legacy keys
    crate::migrate_plaintext_key(&key_store, use_kr);
    crate::migrate_keyring_to_per_provider(
        &key_store,
        &file_cfg.api_url,
        &file_cfg.llm_api_url,
        use_kr,
    );

    // Load API keys — cross-scope fallback for both (STT → LLM → Recap,
    // LLM → STT → Recap) so a partial keystore where the user saved the
    // vendor key in just one scope still drives every dispatch path. See
    // `has_any_scope_key`. Returns `Option<String>` exactly like the
    // single-scope loader so the rest of init is unchanged.
    let transcription_provider = Provider::from_url(&file_cfg.api_url);
    let llm_provider = Provider::from_url(&file_cfg.llm_api_url);
    let stored_key = load_key_any_scope(
        &key_store,
        transcription_provider,
        KeyringScope::Stt(transcription_provider),
        use_kr,
    );
    let stored_llm_key = load_key_any_scope(
        &key_store,
        llm_provider,
        KeyringScope::Llm(llm_provider),
        use_kr,
    );

    log(&format!(
        "FFI init: provider={}, has_key={}, llm_provider={}, llm_enabled={}",
        transcription_provider,
        stored_key.is_some(),
        llm_provider,
        file_cfg.llm_enabled
    ));
    // Print the resolved config path explicitly. Two builds running
    // against different paths (e.g. Xcode debug build pointing at
    // `~/Library/Application Support/dimmy-staging/` while the
    // installed DMG points at `dimmy/`) is invisible without this
    // line — the colleague would see "my settings are empty in dev"
    // with no immediate hint why. One log line per init beats an
    // hour of `find ~/Library | grep dimmy`.
    let config_path_repr = crate::config_path()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "<unresolved>".to_string());
    let build_flavor = crate::build_flavor();
    log(&format!(
        "FFI init: config_path={} build_flavor={}",
        config_path_repr,
        if build_flavor.is_empty() {
            "<default>"
        } else {
            build_flavor
        }
    ));

    // Audio thread
    let audio_buffer = Arc::new(Mutex::new(Vec::<f32>::new()));
    let audio_buffer_secondary = Arc::new(Mutex::new(Vec::<f32>::new()));
    let input_gain_atomic = Arc::new(std::sync::atomic::AtomicU32::new(
        file_cfg.input_gain.to_bits(),
    ));
    let loopback_gain_atomic = Arc::new(std::sync::atomic::AtomicU32::new(
        file_cfg.loopback_gain.to_bits(),
    ));
    let audio_tx = crate::audio::spawn_audio_thread(
        audio_buffer.clone(),
        audio_buffer_secondary.clone(),
        input_gain_atomic.clone(),
        loopback_gain_atomic.clone(),
    );
    // Seed the device-name cache once, while nothing is capturing or
    // tearing down — init is the one moment a live HAL enumeration is
    // guaranteed safe. From here on, config snapshots read the cache
    // and only the user-driven picker calls re-enumerate.
    let _ = crate::audio::list_input_devices();

    let app_state = AppState {
        recording: Mutex::new(false),
        api_key: Mutex::new(stored_key),
        api_url: Mutex::new(file_cfg.api_url),
        api_model: Mutex::new(file_cfg.api_model),
        language: Mutex::new(file_cfg.language),
        prompt: Mutex::new(file_cfg.prompt),
        user_dict: Mutex::new(file_cfg.user_dict),
        shortcut_mode: Mutex::new(file_cfg.shortcut_mode),
        shortcut: Mutex::new(file_cfg.shortcut),
        selected_device: Mutex::new(file_cfg.selected_device.clone()),
        audio_sample_rate: Mutex::new(crate::audio::device_sample_rate(&file_cfg.selected_device)),
        transcript: Mutex::new(String::new()),
        audio_buffer,
        audio_buffer_secondary,
        audio_tx: Mutex::new(audio_tx),
        streaming_active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        llm_enabled: Mutex::new(file_cfg.llm_enabled),
        llm_style: Mutex::new(file_cfg.llm_style),
        llm_tone: Mutex::new(file_cfg.llm_tone),
        llm_custom_prompt: Mutex::new(file_cfg.llm_custom_prompt),
        llm_translate_to: Mutex::new(file_cfg.llm_translate_to),
        llm_api_url: Mutex::new(file_cfg.llm_api_url),
        llm_api_model: Mutex::new(file_cfg.llm_api_model),
        llm_use_same_key: Mutex::new(file_cfg.llm_use_same_key),
        llm_auth_method: Mutex::new(file_cfg.llm_auth_method.clone()),
        recap_auth_method: Mutex::new(file_cfg.recap_auth_method.clone()),
        recap_use_same_key: Mutex::new(file_cfg.recap_use_same_key),
        llm_api_key: Mutex::new(stored_llm_key),
        llm_log_enabled: Mutex::new(file_cfg.llm_log_enabled),
        recap_model_override: Mutex::new(file_cfg.recap_model_override),
        chunk_streaming_enabled: Mutex::new(file_cfg.chunk_streaming_enabled),
        streaming_dictation: Mutex::new(file_cfg.streaming_dictation),
        gemini_cli_enabled: Mutex::new(file_cfg.gemini_cli_enabled),
        telegram_enabled: Mutex::new(file_cfg.telegram_enabled),
        telegram_auto_process: Mutex::new(file_cfg.telegram_auto_process),
        preprocessing_enabled: Mutex::new(file_cfg.preprocessing_enabled),
        audio_debug_enabled: Mutex::new(file_cfg.audio_debug_enabled),
        ggml_debug_logging: Mutex::new(file_cfg.ggml_debug_logging),
        use_keyring: Mutex::new(file_cfg.use_keyring),
        stt_mode: Mutex::new(file_cfg.stt_mode),
        local_model: Mutex::new(file_cfg.local_model),
        local_stt_backend: Mutex::new(file_cfg.local_stt_backend),
        qwen_asr_model: Mutex::new(file_cfg.qwen_asr_model),
        nemotron_model: Mutex::new(file_cfg.nemotron_model),
        live_captions_enabled: Mutex::new(file_cfg.live_captions_enabled),
        call_detect_enabled: Mutex::new(file_cfg.call_detect_enabled),
        call_detect_auto_record: Mutex::new(file_cfg.call_detect_auto_record),
        call_detect_excluded_apps: Mutex::new(file_cfg.call_detect_excluded_apps),
        call_detect_cooldown_secs: Mutex::new(file_cfg.call_detect_cooldown_secs),
        call_detect_min_active_secs: Mutex::new(file_cfg.call_detect_min_active_secs),
        call_detect_timeout_cooldown_secs: Mutex::new(file_cfg.call_detect_timeout_cooldown_secs),
        save_audio_in_history: Mutex::new(file_cfg.save_audio_in_history),
        history_audio_keep_days: Mutex::new(file_cfg.history_audio_keep_days),
        history_audio_max_mb: Mutex::new(file_cfg.history_audio_max_mb),
        auto_recap_threshold_secs: Mutex::new(file_cfg.auto_recap_threshold_secs),
        meeting_generate_recap: Mutex::new(file_cfg.meeting_generate_recap),
        diarization_enabled: Mutex::new(file_cfg.diarization_enabled),
        filler_removal_enabled: Mutex::new(file_cfg.filler_removal_enabled),
        llm_mode: Mutex::new(file_cfg.llm_mode),
        local_llm_model: Mutex::new(file_cfg.local_llm_model),
        border_style: Mutex::new(file_cfg.border_style),
        waveform_style: Mutex::new(file_cfg.waveform_style),
        overlay_position: Mutex::new(file_cfg.overlay_position),
        keep_in_clipboard: Mutex::new(file_cfg.keep_in_clipboard),
        input_gain: input_gain_atomic,
        loopback_gain: loopback_gain_atomic,
        meeting_chunk_secs: Mutex::new(file_cfg.meeting_chunk_secs),
        meeting_storage_path: Mutex::new(file_cfg.meeting_storage_path),
        terms_accepted_version: Mutex::new(file_cfg.terms_accepted_version),
        analytics_consent: Mutex::new(file_cfg.analytics_consent),
        crash_reports_consent: Mutex::new(file_cfg.crash_reports_consent),
        notion_target_id: Mutex::new(file_cfg.notion_target_id),
        notion_target_kind: Mutex::new(file_cfg.notion_target_kind),
        notion_target_title: Mutex::new(file_cfg.notion_target_title),
        notion_auto_send: Mutex::new(file_cfg.notion_auto_send),
        calendar_context_enabled: Mutex::new(file_cfg.calendar_context_enabled),
        confluence_site: Mutex::new(file_cfg.confluence_site),
        confluence_email: Mutex::new(file_cfg.confluence_email),
        confluence_space_id: Mutex::new(file_cfg.confluence_space_id),
        confluence_space_key: Mutex::new(file_cfg.confluence_space_key),
        confluence_space_name: Mutex::new(file_cfg.confluence_space_name),
        confluence_parent_id: Mutex::new(file_cfg.confluence_parent_id),
        confluence_auto_send: Mutex::new(file_cfg.confluence_auto_send),
        audio_source: Mutex::new(file_cfg.audio_source),
        key_store,
        audio_debug_session_dir: Mutex::new(None),
        window_anchor: Mutex::new(None),
        stats_total_words: Mutex::new(file_cfg.stats_total_words),
        stats_total_speaking_secs: Mutex::new(file_cfg.stats_total_speaking_secs),
        app_rules: Mutex::new(file_cfg.app_rules.clone()),
        current_app_context: Mutex::new(crate::app_rules::AppContext::default()),
        history_store: Mutex::new({
            let history_db = crate::config_dir_path()
                .map(|p| p.join("history.db"))
                .unwrap_or_else(|| std::path::PathBuf::from("history.db"));
            crate::history::HistoryStore::new(&history_db).ok()
        }),
    };

    // Apply ggml debug toggle to the gpu_diag trampoline before any model
    // load. set_ggml_debug_enabled is the lock-free side of the AtomicBool
    // the C-ABI log callback reads on every line.
    crate::gpu_diag::set_ggml_debug_enabled(file_cfg.ggml_debug_logging);

    // GPU stability telemetry: read the sticky known-bad marker the
    // previous run may have left on disk. We do NOT eagerly probe the
    // GPU at init time (the probe has side effects: env-var mutation,
    // ggml backend init, library loads); instead we report the
    // *intended* backend (compile-time feature) and whether last run
    // crashed during GPU init. perf.gpu_status fires every launch;
    // error.gpu_crash fires only on the launch immediately after a
    // crash, so that we can compute "GPU crashes per N launches"
    // independently of whether the user actually triggered a
    // local-STT call this session.
    let known_bad_record = crate::gpu_health::read_known_bad();
    let known_bad_found = known_bad_record.is_some();
    let compiled_backend = compiled_gpu_backend();
    crate::telemetry::track(crate::telemetry::Event::PerfGpuStatus {
        backend: compiled_backend,
        fell_back_to_cpu: known_bad_found,
        known_bad: known_bad_found,
    });
    if let Some(rec) = known_bad_record {
        crate::telemetry::track(crate::telemetry::Event::ErrorGpuCrash {
            backend: compiled_backend,
            // `context` is a free-form Rust string written by us at
            // crash recovery time (e.g. "whisper_load: <path>"); the
            // sanitize::scrub_path filter applied by `looks_like_secret`
            // before send guards against any path leakage.
            context: rec.context,
        });
    }

    match GLOBAL_STATE.set(app_state) {
        Ok(()) => {
            log("FFI init complete");
            write_init_trace("P5: GLOBAL_STATE set, init complete");

            // A Core ML encoder downloaded but never compiled (the app quit
            // first, or it failed) is prepared now, not inside the first
            // meeting that happens to need it.
            if let Some(st) = GLOBAL_STATE.get() {
                if let Ok(model) = st.local_model.lock().map(|m| m.clone()) {
                    crate::coreml_encoder::prepare_in_background(&model);
                }
            }

            // Emit app.started — once per process. The cold-start figure
            // includes everything between dimmy_init entry and now
            // (panic-hook setup, config load, key migration, etc).
            let cold_start_ms = init_start.elapsed().as_millis() as u64;
            crate::telemetry::track(crate::telemetry::Event::AppStarted {
                version: env!("CARGO_PKG_VERSION"),
                os: crate::telemetry::events::os_name(),
                arch: crate::telemetry::events::arch_name(),
                cold_start_ms,
            });

            // Periodic-on-startup snapshot of the user-dict size. Lets
            // us see the distribution of dict-using vs not-using
            // installs + power-user tail. Bucketed via sanitize so
            // we can never fingerprint a specific dictionary count.
            {
                let st_for_dict = state();
                let dict_len = st_for_dict.user_dict.lock().map(|d| d.len()).unwrap_or(0);
                crate::telemetry::track(crate::telemetry::Event::UserDictSizeSnapshot {
                    size_bucket: crate::telemetry::sanitize::bucket_dict_size(dict_len),
                });
            }

            // Background history-audio retention. Runs once 5 s after
            // init (lets the rest of the app settle) then once per
            // hour. Bounded I/O — only touches files in
            // <config>/history_audio/. Best-effort.
            std::thread::Builder::new()
                .name("history-audio-prune".into())
                .spawn(|| {
                    std::thread::sleep(std::time::Duration::from_secs(5));
                    loop {
                        let st = state();
                        let keep_days = st.history_audio_keep_days.lock().map(|n| *n).unwrap_or(30);
                        let max_mb = st.history_audio_max_mb.lock().map(|n| *n).unwrap_or(5_000);
                        if let Some(dir) = crate::history_audio_dir() {
                            match crate::history::prune_audio_dir(&dir, keep_days, max_mb) {
                                Ok((removed, bytes)) => {
                                    if removed > 0 {
                                        log(&format!(
                                            "[HistoryAudio] pruned {} files / {:.1} MB",
                                            removed,
                                            bytes as f64 / 1_048_576.0
                                        ));
                                    }
                                }
                                Err(e) => log(&format!("[HistoryAudio] prune err: {}", e)),
                            }
                        }
                        // audio_debug retention (audit 2026-07-02): sessions
                        // used to accumulate forever. Fixed 7-day / 500 MB
                        // budget — diagnostic data, deliberately no knobs.
                        if let Some(dir) = crate::audio_debug_dir() {
                            match crate::prune_audio_debug_dirs(&dir, 7, 500 * 1024 * 1024) {
                                Ok((removed, bytes)) => {
                                    if removed > 0 {
                                        log(&format!(
                                            "[AudioDebug] pruned {} session dirs / {:.1} MB",
                                            removed,
                                            bytes as f64 / 1_048_576.0
                                        ));
                                    }
                                }
                                Err(e) => log(&format!("[AudioDebug] prune err: {}", e)),
                            }
                        }
                        std::thread::sleep(std::time::Duration::from_secs(3600));
                    }
                })
                .ok();

            0
        }
        Err(_) => {
            log("ERROR: dimmy_init() called twice");
            -1
        }
    }
}

/// Public FFI entry. Wraps the body in `catch_unwind` so any panic
/// inside the inner init (config load, audio thread spawn, telemetry
/// init, …) is converted to a -1 return value rather than aborting the
/// host process via __fastfail. Without this, a panic crossing the
/// `extern "C"` boundary force-aborts (rustc ≥1.81 guarantees the abort
/// — defined behaviour, see core/Cargo.toml panic-strategy note). The
/// C# host can then surface a normal error to the user.
#[no_mangle]
pub extern "C" fn dimmy_init() -> c_int {
    // Negative-space backstop for test builds: a `test-ffi` binary MUST run
    // against an isolated config dir. Refusing init here means even a manual
    // `cargo test` without the harness env cannot reach a user's live data
    // (config_dir_path() would already return None, but a loud refusal beats
    // a silent defaults-only run). Never compiled into shipping builds.
    #[cfg(feature = "test-ffi")]
    {
        let isolated = std::env::var("DIMMY_TEST_CONFIG_DIR")
            .map(|d| !d.is_empty())
            .unwrap_or(false);
        if !isolated {
            eprintln!(
                "dimmy_init REFUSED: test-ffi builds must set DIMMY_TEST_CONFIG_DIR \
                 to a disposable temp dir (protects the real user config). \
                 See docs/dev/testing.md."
            );
            write_init_trace("REFUSED: test-ffi without DIMMY_TEST_CONFIG_DIR");
            return -1;
        }
    }
    write_init_trace("P0: dimmy_init entered");
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(dimmy_init_inner));
    match result {
        Ok(rc) => {
            write_init_trace(&format!("P_OK: dimmy_init returning {}", rc));
            if rc == 0 {
                warm_local_stt(state());
            }
            rc
        }
        Err(payload) => {
            let msg = if let Some(s) = payload.downcast_ref::<String>() {
                s.clone()
            } else if let Some(s) = payload.downcast_ref::<&'static str>() {
                (*s).to_string()
            } else {
                "(unknown panic payload)".to_string()
            };
            write_init_trace(&format!("P_PANIC: dimmy_init body panicked: {}", msg));
            -1
        }
    }
}

/// Which local dictation backend to load at startup, if any.
fn local_stt_to_warm<'a>(stt_mode: &str, backend: &'a str) -> Option<&'a str> {
    if stt_mode != "local" {
        return None;
    }
    match backend {
        "nemotron" => None,
        "" => Some("whisper"),
        b => Some(b),
    }
}

/// Load the local dictation model on a background thread right after init.
/// The first dictation after a start used to pay the cold load (~5 s with
/// Parakeet on Windows, measured 2026-11-07) while its chunks queued up.
/// One second of silence through the backend's own path loads and caches
/// the model; the text is discarded and an empty result still counts.
fn warm_local_stt(st: &AppState) {
    let stt_mode = st.stt_mode.lock().map(|s| s.clone()).unwrap_or_default();
    let backend = st
        .local_stt_backend
        .lock()
        .map(|s| s.clone())
        .unwrap_or_default();
    let Some(backend) = local_stt_to_warm(&stt_mode, &backend).map(str::to_string) else {
        return;
    };
    let language = st.language.lock().map(|l| l.clone()).unwrap_or_default();
    let whisper_model = st.local_model.lock().map(|m| m.clone()).unwrap_or_default();
    std::thread::spawn(move || {
        let started = std::time::Instant::now();
        let silence = vec![0.0f32; 16_000];
        let outcome: Result<(), String> = match backend.as_str() {
            "parakeet" => crate::parakeet::warmup().map_err(|e| e.to_string()),
            "qwen" => crate::qwen_asr::transcribe(&silence, &qwen_asr_variant(), &language)
                .map(|_| ())
                .map_err(|e| e.to_string()),
            "whistle" => crate::whistle::transcribe(&silence, &language, &[])
                .map(|_| ())
                .map_err(|e| e.to_string()),
            _ => match crate::local_stt::transcribe_local(
                &crate::local_stt::model_path(&whisper_model),
                &silence,
                &language,
                "",
            ) {
                Ok(_) | Err(crate::error::TranscribeError::Empty) => Ok(()),
                Err(e) => Err(e.to_string()),
            },
        };
        log(&format!(
            "[Warmup] local STT {} in {} ms: {}",
            backend,
            started.elapsed().as_millis(),
            match &outcome {
                Ok(()) => "ready".to_string(),
                Err(e) => crate::truncate_utf8(e, 200).to_string(),
            }
        ));
    });
}

/// Shut down: stop audio, save config and clean up.
#[no_mangle]
pub extern "C" fn dimmy_shutdown() {
    if let Some(st) = GLOBAL_STATE.get() {
        // Stop audio stream first — release microphone handle before process exits
        if let Ok(tx) = st.audio_tx.lock() {
            let _ = tx.send(AudioCommand::Stop);
            log("Audio stream stopped on shutdown");
        }
        // Clear recording flag
        if let Ok(mut r) = st.recording.lock() {
            *r = false;
        }
        // Postcondition: recording must be false after shutdown
        if let Ok(r) = st.recording.lock() {
            assert!(
                !*r,
                "dimmy_shutdown: recording flag must be false after shutdown"
            );
        }

        // Small delay to let cpal release the device
        std::thread::sleep(std::time::Duration::from_millis(50));

        // Release whisper and LLM models from VRAM
        crate::local_stt::clear_model_cache();
        crate::local_llm::clear_llm_cache();

        if let Ok(cfg) = crate::snapshot_config(st) {
            save_config_file(&cfg);
            log("Config saved on shutdown");
        }
    }

    // Telemetry: app.session_ended. Best-effort; if SESSION_START was
    // never set (init failed), we skip rather than guess a duration.
    if let Some(start) = SESSION_START.get() {
        let duration_secs = start.elapsed().as_secs();
        let transcribe_count = TRANSCRIBE_COUNT.load(std::sync::atomic::Ordering::Relaxed);
        crate::telemetry::track(crate::telemetry::Event::AppSessionEnded {
            duration_secs,
            transcribe_count,
        });
    }

    log("=== Dimmy FFI shutdown ===");
}

/// Register event callback. The native UI provides a function pointer that
/// receives JSON strings for events (recording_progress, chunk_status, etc.).
#[no_mangle]
pub extern "C" fn dimmy_set_event_callback(cb: extern "C" fn(*const c_char)) {
    if let Ok(mut guard) = EVENT_CALLBACK.lock() {
        *guard = Some(cb);
    }
}

// ── Recording ───────────────────────────────────────────────────────

/// Start recording. Returns 0=OK, -1=no API key, -2=already recording,
/// -3=lock poisoned, -7=meeting in progress (caller should suppress
/// the dictation hotkey — having two captures running concurrently
/// would clobber the meeting's audio_buffer / aec_mic_ring and corrupt
/// the active meeting recording).
/// True from the moment a stop releases `recording` until it has taken the
/// audio buffer: the window in which a new recording would destroy it.
/// Not a `capture::Owner` state: it also covers a stop that runs with no
/// dictation claim (it still reads and clears the buffer), which the owner
/// cannot see, so moving it there would not be equivalent.
static STOP_DRAINING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The dictation (DICTATION_GEN) whose realtime socket failed; 0 for none.
static STREAM_FAILED_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn stop_drain_settled(flag: &std::sync::atomic::AtomicBool, timeout: std::time::Duration) -> bool {
    let started = std::time::Instant::now();
    while flag.load(std::sync::atomic::Ordering::SeqCst) {
        if started.elapsed() >= timeout {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    true
}

#[no_mangle]
pub extern "C" fn dimmy_start_recording() -> c_int {
    let st = state();

    // A new press during the previous stop's drain would clear the buffer the
    // stop has not read yet: a 1.7 s dictation vanished that way, press to
    // press under a fast hand (2026-10-30). Wait for the audio, not past it.
    if !stop_drain_settled(&STOP_DRAINING, std::time::Duration::from_millis(1500)) {
        log("[StartRec] previous stop still draining — press ignored (rc=-2)");
        return -2;
    }

    // Block dictation when a meeting is recording. The audio thread
    // can only host one capture configuration at a time — letting the
    // pill hijack it would silently truncate the meeting's WAV files
    // (synth_len would peg at 0 and the worker would write nothing
    // until the user clicks Stop). User-explicit fix request 2026-05-08.
    {
        let meeting_active = MEETING.lock().map(|g| g.is_some()).unwrap_or(false);
        if meeting_active {
            log("[StartRec] suppressed — meeting recording in progress (rc=-7)");
            return -7;
        }
    }

    let mut recording = match st.recording.lock() {
        Ok(r) => r,
        Err(_) => return -3,
    };
    if *recording {
        return -2;
    }

    // Fail fast: no API key (only required for cloud STT mode)
    let is_local = st
        .stt_mode
        .lock()
        .map(|m| m.as_str() == "local")
        .unwrap_or(false);
    if !is_local {
        let has_key = st.api_key.lock().map(|k| k.is_some()).unwrap_or(false);
        if !has_key {
            return -1;
        }
    }

    // The one owner of the capture (crate::capture). Also refuses the short
    // window in which a stopped meeting is still writing out its audio.
    let dictation_id = match crate::capture::claim_dictation() {
        Ok(id) => id,
        Err(crate::capture::Busy::Dictation) => return -2,
        Err(busy) => {
            log(&format!(
                "[StartRec] suppressed — capture held by {busy:?} (rc=-7)"
            ));
            return -7;
        }
    };

    *recording = true;

    let selected_device = st.selected_device.lock().ok().and_then(|d| d.clone());
    // The mic cpal callback resamples to MEETING_CANONICAL_RATE (48 kHz)
    // before pushing to audio_buffer, so the dictation preprocess +
    // STT must use that rate, NOT the device-native rate. Previous code
    // here stored the device rate (e.g. 16 kHz on BT-HFP) which made
    // preprocess interpret a 48 kHz buffer at 16 kHz — 3× slowdown,
    // Whisper hallucinated "Grazie per la visione" on every dictation.
    // Reported 2026-05-20 right after the canonical-rate refactor.
    // (An unused `device_sample_rate` diagnostic call lived here until
    // 2026-07-05: a LIVE HAL enumeration on every dictation start,
    // taken while holding the recording mutex — the exact call class
    // whose teardown race wedged CoreAudio in the rc3 recap freeze.)
    if let Ok(mut sr) = st.audio_sample_rate.lock() {
        *sr = crate::audio::MEETING_CANONICAL_RATE;
    }

    // Dictation captures MIC-ONLY, NOT Mix. (Meeting still uses Mix —
    // it needs AEC to cancel the loopback echo.)
    //
    // Why NOT Mix here: in Mix mode the mic is routed through the AEC
    // ring (`aec_mic_ring`, capped at 1 s) and the AEC3 + DeepFilterNet
    // worker drains it. When that worker can't keep realtime — a 48 kHz
    // stereo mic + heavy NN denoise in a noisy room — the ring overflows
    // and DROPS the oldest samples. Proven 2026-07-01: a 41 s and a 53 s
    // dictation each landed only ~37 % of their samples in the buffer
    // (15.6 s / 19.9 s), so Whisper transcribed a truncated fragment and
    // the user rightly reported "this isn't what I dictated". Dictation
    // has no loopback echo to cancel, so AEC buys nothing here and costs
    // 60 % of the audio.
    //
    // Mic-only makes the mic callback write straight to `audio_buffer`
    // (no ring, no worker, no drop). Trade-off: no realtime AEC/denoise
    // on dictation — but full raw audio to STT beats a denoised 37 %
    // fragment every time. The pill amplitude visualizer reads mic level
    // (loopback empty in Mic mode), which is exactly what dictation wants.
    let source = crate::audio::AudioSource::Mic;
    let _ = st.audio_tx.lock().map(|tx| {
        tx.send(AudioCommand::Start {
            device_name: selected_device,
            source,
        })
    });

    // Denoise as the audio arrives instead of in one lump once the hotkey is
    // released — the cost then rides along with the recording rather than
    // landing on the user as dead wait. Only for the passthrough preprocess
    // route: the VAD + AGC routes rewrite the whole 48 kHz buffer at stop, so
    // until then there is nothing for this to work on. See `gtcrn::live`.
    #[cfg(feature = "denoise-gtcrn")]
    {
        let stt_mode = st
            .stt_mode
            .lock()
            .map(|m| m.clone())
            .unwrap_or_else(|_| "cloud".to_string());
        let preprocessing = st.preprocessing_enabled.lock().map(|p| *p).unwrap_or(true);
        let route = crate::preprocess::preprocess_route(preprocessing, &stt_mode);
        if stt_mode == "local" && matches!(route, crate::preprocess::PreprocessRoute::Raw) {
            crate::gtcrn::live::begin(
                crate::audio::MEETING_CANONICAL_RATE,
                st.audio_buffer.clone(),
            );
        } else {
            crate::gtcrn::live::abandon();
        }
    }

    // Realtime streaming dictation. When `streaming_dictation` is on the
    // host types each finished segment at the cursor as you speak. Engine
    // choice follows the user's STT mode:
    //   • cloud STT  → Deepgram WebSocket (lowest latency), if a Deepgram
    //                  key is saved (engine="deepgram", handled here).
    //   • local STT  → the chunked local path below drives the typing with
    //                  whisper/Parakeet (engine="local-stream").
    // Gating on `!is_local` is load-bearing: a leftover Deepgram key must
    // NOT hijack streaming when the user picked a LOCAL backend — otherwise
    // local typing never fires (the "non va" report, 2026-06-06).
    let streaming_on = st.streaming_dictation.lock().map(|b| *b).unwrap_or(false);
    // A new dictation: earlier live text is dead from here on.
    let gen = DICTATION_GEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    retire_streamer();
    let use_kr = st.use_keyring.lock().map(|k| *k).unwrap_or(false);
    // Engine selection. Derived from the STT provider the user already picked,
    // so "I chose OpenAI for voice input" means OpenAI here too — no second
    // setting to keep in sync with the first.
    //
    // The Deepgram arm is the fallback, NOT the default, and it preserves the
    // behaviour that shipped before this engine existed: a saved Deepgram key
    // drove streaming whatever cloud provider was selected. Users on a
    // provider with no realtime engine (Groq, Together) therefore keep the
    // streaming they have today instead of silently losing it.
    let streaming_provider = if streaming_on && !is_local {
        let api_url = st.api_url.lock().map(|u| u.clone()).unwrap_or_default();
        let oai_key = if Provider::from_url(&api_url) == Provider::OpenAI {
            crate::load_key_with_store(&st.key_store, KeyringScope::Stt(Provider::OpenAI), use_kr)
        } else {
            None
        };
        match oai_key {
            Some(k) => Some((Provider::OpenAI, k)),
            None => crate::load_key_with_store(
                &st.key_store,
                KeyringScope::Stt(Provider::Deepgram),
                use_kr,
            )
            .map(|k| (Provider::Deepgram, k)),
        }
    } else {
        None
    };
    let streaming_active = streaming_provider.is_some();
    if let Some((provider, key)) = streaming_provider {
        if let Ok(mut b) = st.audio_buffer.lock() {
            b.clear();
        }
        let language = st.language.lock().map(|l| l.clone()).unwrap_or_default();
        let prompt_base = st.prompt.lock().map(|p| p.clone()).unwrap_or_default();
        let user_dict = st.user_dict.lock().map(|d| d.clone()).unwrap_or_default();
        let engine_label = if provider == Provider::OpenAI {
            "openai"
        } else {
            "deepgram"
        };
        let on_chunk: Arc<crate::deepgram_stream::StreamCallback> =
            Arc::new(move |delta: &str, cumulative: &str, is_final: bool| {
                if !dictation_is_current(gen) {
                    return;
                }
                let payload = serde_json::json!({
                    "delta": delta,
                    "cumulative": cumulative,
                    "is_final": is_final,
                    "engine": engine_label,
                })
                .to_string();
                #[cfg(feature = "pc-router")]
                crate::pc_router::shadow_observe(cumulative);
                emit_event("stt_chunk", &payload);
            });
        let streamer = if provider == Provider::OpenAI {
            let api_model = st.api_model.lock().map(|m| m.clone()).unwrap_or_default();
            let model = realtime_model_for(&api_model);
            log(&format!(
                "[StartRec] openai streaming dictation spawned (model={})",
                model
            ));
            ActiveStreamer::OpenAi(crate::openai_stream::OpenAiStreamer::start(
                st.audio_buffer.clone(),
                crate::audio::MEETING_CANONICAL_RATE,
                key,
                model,
                language,
                // This model family takes context and literal terms as two
                // separate fields, so the dictionary is NOT folded into the
                // prompt the way whisper-style biasing needs.
                prompt_base,
                user_dict,
                on_chunk,
            ))
        } else {
            log("[StartRec] deepgram streaming dictation spawned");
            ActiveStreamer::Deepgram(crate::deepgram_stream::DeepgramStreamer::start(
                st.audio_buffer.clone(),
                crate::audio::MEETING_CANONICAL_RATE,
                key,
                language,
                // Empty base => default wss://api.deepgram.com/v1/listen; the
                // streamer's compose_deepgram_ws_url appends model + params.
                String::new(),
                crate::compose_stt_prompt(&prompt_base, &user_dict),
                on_chunk,
            ))
        };
        if let Ok(mut slot) = STREAMING.lock() {
            *slot = Some(streamer);
        }
    }

    // Realtime chunked transcriber — backend-agnostic. Two modes:
    //   • typing  : `streaming_dictation` ON, no Deepgram key, local STT →
    //               the chunked engine drives live cursor typing
    //               (engine="local-stream"); the host injects each delta
    //               and suppresses the final paste, same contract as the
    //               Deepgram streaming path. Works with whisper OR Parakeet.
    //   • caption : `chunk_streaming_enabled` ON → live subtitle overlay
    //               only (engine = backend name); final paste still happens
    //               (the stop path uses chunked_final as the transcript).
    // Whisper keeps up only on GPU; Parakeet is realtime on CPU. If a
    // backend can't keep pace the captions/typing simply lag — no crash.
    // Skipped entirely when Deepgram streaming already owns the capture.
    let chunked_on = st
        .chunk_streaming_enabled
        .lock()
        .map(|b| *b)
        .unwrap_or(false);
    let local_backend = st
        .local_stt_backend
        .lock()
        .map(|b| b.clone())
        .unwrap_or_default();
    let local_backend = effective_local_backend(&local_backend).to_string();
    let local_typing = streaming_on && !streaming_active && is_local;
    let chunked_captions = !streaming_active && !local_typing && is_local && chunked_on;
    if let Ok(mut e) = DICTATION_ENGINE.lock() {
        *e = if streaming_active {
            // Telemetry distinguishes the two cloud engines: a latency or
            // accuracy regression that shows up on one and not the other is
            // otherwise invisible in the aggregate.
            match STREAMING
                .lock()
                .ok()
                .and_then(|s| s.as_ref().map(|s| s.label()))
            {
                Some("openai") => "openai_stream",
                _ => "deepgram_stream",
            }
        } else if local_typing {
            "local_stream"
        } else if chunked_captions {
            "chunked_caption"
        } else {
            "batch"
        };
    }
    // An execute session runs each command while the user talks, so it needs
    // words as they are said, on the engine the user chose. Nemotron streams;
    // the others get the audio cut where the speaker pauses (see
    // `ChunkedTranscriber::start_utterances`): a fixed chunk (5 s Parakeet,
    // 15 s Whisper) arrives when a command is long over.
    let execute = matches!(
        crate::dictation_session::phase(),
        crate::dictation_session::Phase::Recording {
            kind: crate::dictation_session::Kind::Execute,
            ..
        }
    );
    let execute_live = execute
        && !streaming_active
        && is_local
        && local_backend == "nemotron"
        && crate::nemotron::bundle_present();
    let execute_utterances = cfg!(feature = "pc-router")
        && execute
        && !streaming_active
        && is_local
        && local_backend != "nemotron";
    if execute_live || (local_typing || chunked_captions) && local_backend == "nemotron" {
        // Nemotron streams for real, so it takes the streaming slot instead
        // of the chunked engine. Typing mode keeps the "local-stream" label
        // the hosts already type at the cursor; caption mode uses the
        // backend name, exactly like the chunked path below.
        if let Ok(mut b) = st.audio_buffer.lock() {
            b.clear();
        }
        let language = st.language.lock().map(|l| l.clone()).unwrap_or_default();
        let (language, keywords) = if execute {
            let language = pc_session_language(&language);
            let mut keywords = dictionary_keywords();
            keywords.extend(crate::pc_control::bias_words());
            log(&format!(
                "[StartRec] execute session: language {:?}, {} bias words",
                language,
                keywords.len()
            ));
            (language, keywords)
        } else {
            (language, dictionary_keywords())
        };
        let engine = if local_typing {
            "local-stream"
        } else {
            "nemotron"
        };
        let on_chunk: Arc<crate::nemotron::ChunkCallback> = Arc::new(
            move |backspace: usize, delta: &str, cumulative: &str, is_final: bool| {
                if !dictation_is_current(gen) {
                    return;
                }
                // `backspace`: characters the host deletes before typing
                // `delta` (a word the engine corrected). Absent elsewhere.
                let payload = serde_json::json!({
                    "backspace": backspace,
                    "delta": delta,
                    "cumulative": cumulative,
                    "is_final": is_final,
                    "engine": engine,
                })
                .to_string();
                #[cfg(feature = "pc-router")]
                crate::pc_router::shadow_observe(cumulative);
                emit_event("stt_chunk", &payload);
            },
        );
        log(&format!(
            "[StartRec] nemotron live dictation spawned ({engine})"
        ));
        let streamer = crate::nemotron::Streamer::start(
            st.audio_buffer.clone(),
            crate::audio::MEETING_CANONICAL_RATE,
            language,
            keywords,
            on_chunk,
        );
        if let Ok(mut slot) = STREAMING.lock() {
            *slot = Some(ActiveStreamer::Nemotron(streamer));
        }
    } else if local_typing || chunked_captions || execute_utterances {
        // Clear any zombie buffer from a previous run so the worker
        // doesn't transcribe stale audio. The audio thread refills it.
        if let Ok(mut b) = st.audio_buffer.lock() {
            b.clear();
        }
        // A command session with no language set listens in the user's own
        // (see `pc_session_language`); dictation keeps what is configured.
        let chunk_language = |configured: String| {
            if execute_utterances {
                pc_session_language(&configured)
            } else {
                configured
            }
        };
        // Per-chunk transcriber for the active local backend.
        let transcribe_fn: Arc<crate::chunked_stt::TranscribeFn> = if local_backend == "parakeet" {
            Arc::new(|pcm: &[f32]| crate::parakeet::transcribe(pcm))
        } else if local_backend == "qwen" {
            let variant = qwen_asr_variant();
            let language =
                chunk_language(st.language.lock().map(|l| l.clone()).unwrap_or_default());
            Arc::new(move |pcm: &[f32]| {
                crate::qwen_asr::transcribe(pcm, &variant, &language).map(|t| t.text)
            })
        } else if local_backend == "whistle" {
            let language =
                chunk_language(st.language.lock().map(|l| l.clone()).unwrap_or_default());
            let keywords = dictionary_keywords();
            Arc::new(move |pcm: &[f32]| crate::whistle::transcribe(pcm, &language, &keywords))
        } else {
            let model_filename = st.local_model.lock().map(|m| m.clone()).unwrap_or_default();
            let model_path = crate::local_stt::model_path(&model_filename);
            let language =
                chunk_language(st.language.lock().map(|l| l.clone()).unwrap_or_default());
            let prompt_base = st.prompt.lock().map(|p| p.clone()).unwrap_or_default();
            let user_dict = st.user_dict.lock().map(|d| d.clone()).unwrap_or_default();
            let prompt = crate::compose_stt_prompt(&prompt_base, &user_dict);
            Arc::new(move |pcm: &[f32]| {
                crate::local_stt::transcribe_local(&model_path, pcm, &language, &prompt)
            })
        };
        let engine = if local_typing {
            "local-stream".to_string()
        } else {
            local_backend.clone()
        };
        let typing = local_typing;
        let on_chunk: Arc<crate::chunked_stt::ChunkCallback> =
            Arc::new(move |delta: &str, cumulative: &str, is_final: bool| {
                if !dictation_is_current(gen) {
                    return;
                }
                // Typing mode: prefix a space so cursor-injected segments
                // don't run together — the chunked delta carries no leading
                // space (cumulative inserts one between segments).
                let out_delta = if typing && !delta.is_empty() && cumulative.len() > delta.len() {
                    format!(" {}", delta)
                } else {
                    delta.to_string()
                };
                let payload = serde_json::json!({
                    "delta": out_delta,
                    "cumulative": cumulative,
                    "is_final": is_final,
                    "engine": engine,
                })
                .to_string();
                #[cfg(feature = "pc-router")]
                if execute_utterances {
                    crate::pc_router::utterance(cumulative, is_final);
                } else {
                    crate::pc_router::shadow_observe(cumulative);
                }
                emit_event("stt_chunk", &payload);
            });
        // Both chunked modes require `is_local`, so the route decision here
        // reduces to the preprocessing toggle — but go through the same pure
        // function the batch path uses so the two can never drift apart.
        let preprocessing_on = st.preprocessing_enabled.lock().map(|b| *b).unwrap_or(true);
        let vad_trim = matches!(
            crate::preprocess::preprocess_route(preprocessing_on, "local"),
            crate::preprocess::PreprocessRoute::Full
        );
        let transcriber = if execute_utterances {
            crate::chunked_stt::ChunkedTranscriber::start_utterances(
                st.audio_buffer.clone(),
                crate::audio::MEETING_CANONICAL_RATE,
                vad_trim,
                transcribe_fn,
                // The page a click loaded is read while the next command is
                // being said, so the command finds what is on screen now.
                Arc::new(crate::pc_appcmds::capture_foreground),
                on_chunk,
            )
        } else {
            // 3 s chunks + 500 ms overlap (chunked_smoke A/B 2026-05-06).
            crate::chunked_stt::ChunkedTranscriber::start(
                st.audio_buffer.clone(),
                crate::audio::MEETING_CANONICAL_RATE,
                crate::chunked_stt::chunk_secs_for_backend(
                    &local_backend,
                    // Realtime typing always shows text as you speak; the
                    // chunked path only does when captions are switched on.
                    local_typing
                        || *st
                            .live_captions_enabled
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()),
                ),
                500,
                vad_trim,
                transcribe_fn,
                on_chunk,
            )
        };
        if let Ok(mut slot) = CHUNKED.lock() {
            *slot = Some(transcriber);
        }
        log(&format!(
            "[StartRec] chunked-stt worker spawned (backend={}, mode={})",
            local_backend,
            if execute_utterances {
                "utterances"
            } else if typing {
                "typing/local-stream"
            } else {
                "caption"
            }
        ));
    }

    if let Ok(mut slot) = RECORDING_STARTED_AT.lock() {
        *slot = Some(std::time::Instant::now());
    }

    prewarm_claude_for_dictation(st);

    emit_event("recording_started", "{}");
    emit_dictation_phase("recording", dictation_id);
    0
}

/// Live typing stopped in the middle of a dictation (the realtime socket
/// failed). The dictation itself goes on: its audio is still captured and
/// the batch path transcribes it at stop. Before this the host never
/// learned, and the text simply stopped appearing.
pub(crate) fn emit_stream_failed(engine: &str) {
    let gen = DICTATION_GEN.load(std::sync::atomic::Ordering::SeqCst);
    // The stop then ignores the live text, which ends where the socket
    // failed, and transcribes the whole recording instead.
    STREAM_FAILED_GEN.store(gen, std::sync::atomic::Ordering::SeqCst);
    emit_event(
        "stt_stream_failed",
        &serde_json::json!({
            "engine": engine,
            "dictation": gen,
        })
        .to_string(),
    );
}

/// One `dictation_phase` event per transition of the core's dictation:
/// `recording` (capture claimed), `finishing` (stop running: audio taken,
/// transcription and cleanup under way), `idle` (stop returned). Hosts
/// derive the pill from it instead of guessing with timers.
fn emit_dictation_phase(phase: &str, id: u64) {
    emit_event(
        "dictation_phase",
        &serde_json::json!({ "phase": phase, "id": id }).to_string(),
    );
}

/// Start the `claude` CLI now when this dictation will end in a subscription
/// rewrite, so its startup overlaps the user's speech. Same model resolution
/// as `dimmy_process_with_llm`, or the prewarmed process goes unused.
fn prewarm_claude_for_dictation(st: &AppState) {
    let read = |m: &Mutex<String>| m.lock().map(|s| s.clone()).unwrap_or_default();
    let llm_mode = read(&st.llm_mode);
    let auth_method = read(&st.llm_auth_method);
    let llm_url = read(&st.llm_api_url);
    let translate_to = read(&st.llm_translate_to);
    let inputs = crate::claude_code::PrewarmInputs {
        llm_mode: &llm_mode,
        auth_method: &auth_method,
        llm_url: &llm_url,
        llm_enabled: st.llm_enabled.lock().map(|e| *e).unwrap_or(false),
        translate_to: &translate_to,
        has_app_rules: st.app_rules.lock().map(|r| !r.is_empty()).unwrap_or(false),
    };
    if !crate::claude_code::should_prewarm(&inputs) {
        return;
    }
    let model = read(&st.llm_api_model);
    let model = if model.is_empty() {
        crate::DEFAULT_LLM_MODEL.to_string()
    } else {
        model
    };
    crate::claude_code::prewarm(&model);
}

/// Stop recording and get transcript. Returns transcript length, or negative on error.
/// Transcript is written to `out_buf` (null-terminated).
#[no_mangle]
pub extern "C" fn dimmy_stop_recording(out_buf: *mut c_char, buf_len: c_int) -> c_int {
    // Preconditions: caller must provide a valid buffer
    if out_buf.is_null() || buf_len <= 0 {
        log("ERROR: dimmy_stop_recording called with null buffer or invalid length");
        return -1;
    }

    // Concurrency guard. Multiple stop entry points (toggle hotkey + pill
    // Stop button, or a mashed toggle while whisper is still running) can
    // call this concurrently. They share ONE `audio_buffer`: the first call
    // reads-and-clears it (→ real transcript, saved to History), a second
    // finds it empty and returns "" — and the host's delivery (paste +
    // clipboard) attaches to whichever call it awaited, so a losing empty
    // return silently drops the real transcript's paste. Let only ONE stop
    // run; a concurrent caller gets rc -9 ("stop already in progress"),
    // which the host treats as a silent no-op. The RAII guard clears the
    // flag on every return path.
    static STOP_IN_PROGRESS: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    if STOP_IN_PROGRESS.swap(true, std::sync::atomic::Ordering::SeqCst) {
        log("[StopRec] stop already in progress — ignoring concurrent call (rc=-9)");
        return -9;
    }
    struct StopGuard;
    impl Drop for StopGuard {
        fn drop(&mut self) {
            STOP_IN_PROGRESS.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let _stop_guard = StopGuard;
    // (STOP_IN_PROGRESS spans the whole stop, transcription included: longer
    // than the capture claim, which ends when the audio is out of the buffer.)

    // The session machine follows the core's own stop, not only the host's
    // Stop input: a stop the host called directly still puts it in
    // Finishing. A no-op when the host already did (Finishing stays).
    crate::dictation_session::input(crate::dictation_session::Input::Stop);

    let st = state();

    // Which dictation this stop ends (0: none held the capture). The guard
    // releases the capture on every exit; the normal path releases it as
    // soon as the audio is out of the buffer, not after transcription.
    let dictation_id = match crate::capture::owner() {
        crate::capture::Owner::Dictation { id } => id,
        _ => 0,
    };
    struct CaptureGuard(u64);
    impl Drop for CaptureGuard {
        fn drop(&mut self) {
            crate::capture::release_dictation();
            if self.0 > 0 {
                emit_dictation_phase("idle", self.0);
            }
        }
    }
    let _capture_guard = CaptureGuard(dictation_id);
    if dictation_id > 0 {
        emit_dictation_phase("finishing", dictation_id);
    }

    // Consume the recording-start instant up front so it is cleared on EVERY
    // exit path (the early returns below for empty/muted buffer must not leave
    // a stale Instant for the next recording's capture-ratio to misread).
    // Measured here it also excludes the stop-processing overhead, so it
    // reflects the true recording duration. Used by the capture-ratio guard.
    let recording_elapsed = RECORDING_STARTED_AT
        .lock()
        .ok()
        .and_then(|mut s| s.take())
        .map(|i| i.elapsed().as_secs_f64());

    // Wait briefly for audio samples to arrive if the stream just started.
    // The cpal stream can take 100-300ms to produce first samples after Start.
    // Without this, rapid Start→Stop yields an empty buffer.
    {
        let max_wait_ms = 500;
        let poll_ms = 20;
        let mut waited = 0;
        while waited < max_wait_ms {
            if let Ok(b) = st.audio_buffer.lock() {
                if !b.is_empty() {
                    log(&format!(
                        "[StopRec] buffer ready after {}ms ({} samples)",
                        waited,
                        b.len()
                    ));
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(poll_ms));
            waited += poll_ms;
        }
        // Assert: buffer wait did not exceed a reasonable maximum
        assert!(
            waited <= max_wait_ms + poll_ms,
            "dimmy_stop_recording: buffer wait {}ms exceeded max {}ms",
            waited,
            max_wait_ms
        );
        if waited >= max_wait_ms {
            log("[StopRec] WARNING: timed out waiting for audio samples");
            crate::telemetry::report(
                crate::telemetry::Subsystem::Audio,
                "stop_samples_timeout",
                "",
                "",
            );
        }
    }

    // Stop audio capture. A send failure means the audio worker is DEAD
    // (receiver dropped — e.g. it crashed during init): the streams may
    // still be live and the next recording will misbehave, so leave a
    // trace instead of silently pretending the stop landed (audit
    // 2026-07-02).
    match st.audio_tx.lock() {
        Ok(tx) => {
            if tx.send(AudioCommand::Stop).is_err() {
                log("[StopRec] WARN audio worker unreachable (channel closed) — Stop command dropped");
            }
        }
        Err(_) => log("[StopRec] WARN audio_tx lock poisoned — Stop command not sent"),
    }
    struct DrainGuard;
    impl Drop for DrainGuard {
        fn drop(&mut self) {
            STOP_DRAINING.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
    STOP_DRAINING.store(true, std::sync::atomic::Ordering::SeqCst);
    let drain_guard = DrainGuard;
    if let Ok(mut r) = st.recording.lock() {
        *r = false;
    }

    // Small delay to let in-flight audio callbacks flush
    std::thread::sleep(std::time::Duration::from_millis(30));

    // Drain the chunked transcriber BEFORE the audio buffer is cleared.
    // The worker's stop() does one final pass on the trailing audio
    // (everything that arrived after the last 5 s window fired) — if
    // we cleared the buffer first, that final pass would find nothing
    // and the last few seconds of speech would silently disappear from
    // the cumulative transcript. Bug surfaced 2026-05-05 in user
    // testing: "non viene appeso l'ultimo pezzetto".
    let chunked_final = CHUNKED
        .lock()
        .ok()
        .and_then(|mut slot| slot.take())
        .map(|ct| {
            log("[StopRec] draining chunked-stt worker (pre-clear)");
            ct.stop()
        });

    // Drain the Deepgram streaming session, if any. Same pre-clear timing
    // rationale as the chunked worker: stop() flushes the trailing audio
    // to the socket and waits for the final results before returning, so
    // the buffer must still be intact. The returned text is the canonical
    // transcript for history; segments were already injected at the cursor
    // live, so the host suppresses the final paste for streaming sessions.
    let streaming_final = STREAMING
        .lock()
        .ok()
        .and_then(|mut slot| slot.take())
        .map(|s| {
            log(&format!(
                "[StopRec] draining {} streaming worker (pre-clear)",
                s.label()
            ));
            s.stop()
        });

    // Get audio buffer
    let buffer = match st.audio_buffer.lock() {
        Ok(mut b) => {
            let data = b.clone();
            b.clear();
            data
        }
        Err(_) => return -1,
    };
    drop(drain_guard);
    crate::capture::release_dictation();

    // Diagnostic: log buffer stats
    let buf_len_samples = buffer.len();
    let peak = buffer.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
    assert!(
        peak.is_finite(),
        "dimmy_stop_recording: peak amplitude must be finite, got {}",
        peak
    );
    log(&format!(
        "[StopRec] buffer: {} samples, peak amplitude: {:.6}",
        buf_len_samples, peak
    ));

    if buffer.is_empty() {
        log("[StopRec] buffer empty — returning empty");
        return write_to_buf("", out_buf, buf_len);
    }

    // Detect completely silent input (muted mic / privacy blocked)
    if peak < 1e-7 && buf_len_samples > 4800 {
        log("[StopRec] Microphone appears muted (all zeros) — check system settings");
        // source:"capture" routes this to the same visible toast path as STT
        // failures (host OnCoreFailure / handleEvent). Without a source it only
        // set the pill Error state, which is invisible mid-dictation — the whole
        // point of detecting a muted mic is to TELL the user (burned 2026-07-30:
        // user dictated into a muted mic, saw nothing, no idea why).
        emit_event(
            "error",
            r#"{"message":"No audio was captured. Your microphone may be muted, or the wrong input device is selected. Check your system sound settings.","source":"capture","category":"muted_mic"}"#,
        );
        return write_to_buf("", out_buf, buf_len);
    }

    // Detect clipping (>5% of samples at ±1.0) — common with BT headsets
    if peak >= 0.999 && buf_len_samples > 4800 {
        let clipped = buffer.iter().filter(|&&s| s.abs() >= 0.999).count();
        let clip_pct = clipped as f64 / buf_len_samples as f64 * 100.0;
        assert!(
            (0.0..=100.0).contains(&clip_pct),
            "dimmy_stop_recording: clipping percentage must be in [0, 100], got {}",
            clip_pct
        );
        if clip_pct > 5.0 {
            log(&format!("[StopRec] WARNING: {:.1}% of samples clipped — audio may be distorted. Lower mic volume or set input_gain < 1.0", clip_pct));
            emit_event(
                "error",
                r#"{"message":"Microphone input is clipping — lower mic volume in Settings"}"#,
            );
        }
    }

    emit_event("status", r#"{"state":"transcribing"}"#);

    // Process audio and transcribe (blocking)
    let sample_rate = st.audio_sample_rate.lock().map(|s| *s).unwrap_or(16000);
    let stt_mode = st
        .stt_mode
        .lock()
        .map(|m| m.clone())
        .unwrap_or_else(|_| "cloud".to_string());
    // Capture-integrity invariant: how much audio did we actually capture vs
    // how long the user recorded? Mic-mode dictation should land ~100 %; a
    // low ratio means the capture path silently dropped samples (BUG A — the
    // Mix AEC ring dropped ~60 %). We WARN + emit telemetry rather than
    // `assert!`: a shortfall is device/load-dependent (a slow BT-HFP mic on a
    // busy box), not a logic bug, and crashing the app over it would be worse
    // than the drop. Skipped for Deepgram streaming (it clears + rolls the
    // buffer, so buffer.len() isn't the captured total) and while a meeting is
    // active (its buffer grows unbounded by design).
    {
        if let Some(elapsed_secs) = recording_elapsed {
            let captured_secs = buf_len_samples as f64 / sample_rate.max(1) as f64;
            let ratio = captured_secs / elapsed_secs;
            // `elapsed_secs > 3.0` also guarantees a non-zero denominator, so
            // `ratio` is finite; the explicit `is_finite` is belt-and-suspenders
            // so a corrupt reading can never mis-bucket as healthy (`ge_95`).
            if elapsed_secs > 3.0
                && ratio.is_finite()
                && streaming_final.is_none()
                && !meeting_is_active()
            {
                // Dictation captures Mic-only since 2026-07-01; kept explicit
                // so it's obvious what to revisit if that ever varies again.
                let source = "mic";
                if ratio < 0.85 {
                    log(&format!(
                        "[StopRec] WARN capture ratio {:.0}% — captured {:.1}s of {:.1}s recorded \
                         (source={}); capture path may be dropping audio",
                        ratio * 100.0,
                        captured_secs,
                        elapsed_secs,
                        source
                    ));
                }
                crate::telemetry::track(crate::telemetry::Event::DictationCaptureRatio {
                    ratio_bucket: crate::telemetry::sanitize::bucket_capture_ratio(ratio),
                    source,
                });
            }
        }
    }

    let local_model_filename = st
        .local_model
        .lock()
        .map(|m| m.clone())
        .unwrap_or_else(|_| "ggml-base-q8_0.bin".to_string());
    let local_stt_backend = st
        .local_stt_backend
        .lock()
        .map(|m| m.clone())
        .unwrap_or_else(|_| "whisper".to_string());
    let local_stt_backend = effective_local_backend(&local_stt_backend).to_string();
    let api_url = st.api_url.lock().map(|u| u.clone()).unwrap_or_default();
    let api_model = st.api_model.lock().map(|m| m.clone()).unwrap_or_default();
    // API key is only required for cloud mode. A streaming session carries
    // its own Deepgram key and already produced the transcript, so don't
    // short-circuit it on the selected-provider key being absent.
    let api_key = st.api_key.lock().ok().and_then(|k| k.clone());
    if stt_mode == "cloud" && api_key.is_none() && streaming_final.is_none() {
        return write_to_buf("", out_buf, buf_len);
    }
    let language = st.language.lock().map(|l| l.clone()).unwrap_or_default();
    let prompt_base = st.prompt.lock().map(|p| p.clone()).unwrap_or_default();
    let user_dict = st.user_dict.lock().map(|d| d.clone()).unwrap_or_default();
    // Compose the user's free-form prompt + curated vocabulary into a
    // single biasing string. Same path drives both cloud (multipart
    // `prompt` form field) and local Whisper (`initial_prompt`).
    let prompt = crate::compose_stt_prompt(&prompt_base, &user_dict);
    let preprocessing = st.preprocessing_enabled.lock().map(|p| *p).unwrap_or(true);
    // Audio debug: create session directory if enabled
    let audio_debug = st.audio_debug_enabled.lock().map(|d| *d).unwrap_or(false);
    let debug_dir = if audio_debug {
        crate::create_debug_session_dir()
    } else {
        None
    };

    // Build typed audio pipeline: RawAudio → ProcessedAudio. Clone
    // the buffer so the history-audio retention path further down can
    // re-use the original raw samples (preprocess is destructive: VAD
    // trims silence, AGC scales, downsample to 16k discards data).
    // Saving the post-preprocess version would mean replaying back
    // strips out original mic level + breath cues.
    let raw_samples_for_history: Vec<f32> = buffer.clone();
    let raw = crate::audio::RawAudio {
        samples: buffer,
        sample_rate,
    };

    // Save raw audio before preprocessing
    if let Some(ref dir) = debug_dir {
        if let Ok(raw_wav) = raw.to_wav() {
            crate::save_debug_wav(dir, "raw.wav", &raw_wav);
            log(&format!(
                "[Debug] Saved raw.wav ({} bytes) to {:?}",
                raw_wav.len(),
                dir
            ));
        }
    }

    // Route-aware preprocessing. The VAD + dagc pass HELPS local whisper /
    // parakeet (they hallucinate on long silence and want normalized levels)
    // but HURTS cloud STT: Groq/OpenAI/Deepgram already run their own VAD +
    // normalization server-side, so ours is redundant and can only degrade.
    // Proven 2026-07-01: an attenuated mic (input_gain 0.75) produced quiet
    // audio; our VAD mistook the speech for silence and trimmed it, then dagc
    // amplified the leftover noise to clipping — a full 45 s dictation
    // transcribed to "Ah!". For cloud we therefore use the same safe
    // highpass-only path as file-load (removes rumble, touches nothing else).
    // preprocessing_enabled=false still means full passthrough (raw).
    let route = crate::preprocess::preprocess_route(preprocessing, &stt_mode);

    // Close the live denoise started at `dimmy_start_recording`: fold whatever
    // the worker has not reached yet, flush, and park the result for
    // `stt_input_16k`. On any other route nothing was armed and this drops
    // whatever is left over from an earlier recording.
    #[cfg(feature = "denoise-gtcrn")]
    if matches!(route, crate::preprocess::PreprocessRoute::Raw) {
        crate::gtcrn::live::finish(&raw.samples);
    } else {
        crate::gtcrn::live::abandon();
    }

    let processed = match route {
        // Passthrough — unchanged from the pre-refactor behaviour.
        crate::preprocess::PreprocessRoute::Raw => raw.preprocess(false),
        // Local whisper/parakeet: full VAD + AGC, but guarded so a
        // catastrophic collapse falls back to highpass-only instead of
        // shipping degraded audio. On healthy audio this is byte-identical
        // to the old `raw.preprocess(true)` (the guard never trips).
        crate::preprocess::PreprocessRoute::Full => crate::audio::ProcessedAudio {
            samples: crate::preprocess::process_buffer_guarded(&raw.samples, raw.sample_rate),
            sample_rate: raw.sample_rate,
        },
        // Cloud: highpass-only (same safe path as file-load) — unchanged.
        crate::preprocess::PreprocessRoute::HighpassOnly => crate::audio::ProcessedAudio {
            samples: crate::preprocess::process_buffer_for_file_load(&raw.samples, raw.sample_rate),
            sample_rate: raw.sample_rate,
        },
    };
    log(&format!(
        "[StopRec] after preprocess: {} samples (preprocessing={}, stt_mode={})",
        processed.samples.len(),
        preprocessing,
        stt_mode
    ));

    // Save processed audio
    if let Some(ref dir) = debug_dir {
        if let Ok(proc_wav) = processed.to_wav() {
            crate::save_debug_wav(dir, "processed.wav", &proc_wav);
            log(&format!(
                "[Debug] Saved processed.wav ({} bytes)",
                proc_wav.len()
            ));
        }
    }

    if processed.is_empty() {
        log("[StopRec] VAD removed all audio — no speech detected");
        emit_event("error", r#"{"message":"No speech detected"}"#);
        return write_to_buf("", out_buf, buf_len);
    }

    // Route transcription based on stt_mode: "local" or "cloud"
    let transcribe_start = std::time::Instant::now();
    // The chunked transcriber was already drained above (before the
    // audio buffer was cleared) so we just consume its result here.
    // The streaming (Deepgram) and chunked workers were drained above,
    // before the audio buffer was cleared. A NON-EMPTY result from either
    // is canonical — the segments were already typed live, so use it as-is.
    // An EMPTY result means the live session failed (WS dropped, auth
    // error, network blip mid-recording): fall through to a batch pass on
    // the still-intact `processed` audio rather than discarding the whole
    // recording. The host only suppresses the final paste once at least one
    // segment was injected live, so a zero-segment failure still gets pasted
    // from this batch transcript. Work-loss guard, 2026-06-13.
    let had_live = streaming_final.is_some() || chunked_final.is_some();
    // A realtime socket that failed mid-dictation stopped the live text at
    // that point: everything said after it was captured but would never
    // have been transcribed. The whole buffer goes to batch STT instead.
    let stream_failed = STREAM_FAILED_GEN.load(std::sync::atomic::Ordering::SeqCst)
        == DICTATION_GEN.load(std::sync::atomic::Ordering::SeqCst)
        && streaming_final.is_some()
        // Batch needs a key of the selected provider: without one the
        // partial live text is still better than nothing.
        && !(stt_mode == "cloud" && api_key.is_none());
    if stream_failed {
        log("[StopRec] live stream failed mid-dictation — batch STT on the full recording");
    }
    let live_final = live_final_to_keep(streaming_final, chunked_final, stream_failed);
    if had_live && live_final.is_none() {
        log("[StopRec] live streaming/chunked transcript was empty — falling back to batch STT on buffered audio (work-loss guard)");
    }
    let transcript = if let Some(cumulative) = live_final {
        Ok(cumulative)
    } else if stt_mode == "local" {
        if local_stt_backend == "parakeet" {
            log("[StopRec] Local STT mode — backend: parakeet (batch)");
            crate::transcribe::transcribe_audio_local_parakeet(&processed)
        } else if local_stt_backend == "qwen" {
            let variant = qwen_asr_variant();
            log(&format!(
                "[StopRec] Local STT mode — backend: qwen, model: {}",
                variant
            ));
            crate::transcribe::transcribe_audio_local_qwen(&processed, &variant, &language)
        } else if local_stt_backend == "nemotron" {
            log("[StopRec] Local STT mode — backend: nemotron");
            crate::transcribe::transcribe_audio_local_nemotron(
                &processed,
                &language,
                &dictionary_keywords(),
            )
        } else if local_stt_backend == "whistle" {
            log("[StopRec] Local STT mode — backend: whistle");
            crate::transcribe::transcribe_audio_local_whistle(
                &processed,
                &language,
                &dictionary_keywords(),
            )
        } else {
            log(&format!(
                "[StopRec] Local STT mode — backend: whisper, model: {}",
                local_model_filename
            ));
            crate::transcribe::transcribe_audio_local(
                &processed,
                &language,
                &local_model_filename,
                &prompt,
            )
        }
    } else {
        // Cloud mode: existing flow — WAV encode + chunked cloud API
        let cloud_key = api_key.unwrap_or_default();
        let provider = Provider::from_url(&api_url);
        let max_bytes = provider.max_file_bytes();

        match tokio::runtime::Runtime::new() {
            Ok(rt) => rt.block_on(async {
                crate::transcribe::transcribe_chunked(
                    &api_url,
                    &api_model,
                    &cloud_key,
                    processed,
                    &language,
                    &prompt,
                    max_bytes,
                    Some(&|current, total| {
                        emit_event(
                            "chunk_progress",
                            &format!(r#"{{"current":{},"total":{}}}"#, current, total),
                        );
                    }),
                )
                .await
            }),
            Err(e) => Err(crate::error::TranscribeError::Network(format!(
                "could not start the async runtime: {e}"
            ))),
        }
    };

    // Save debug metadata + transcript
    let (transcript_text, transcript_err) = match &transcript {
        Ok(text) => (Some(text.as_str()), None),
        Err(e) => (None, Some(format!("{}", e))),
    };

    if let Some(ref dir) = debug_dir {
        let device_name = st
            .selected_device
            .lock()
            .ok()
            .and_then(|d| d.clone())
            .unwrap_or_default();
        let llm_style = st
            .llm_style
            .lock()
            .map(|s| s.as_str().to_string())
            .unwrap_or_default();
        let llm_tone = st
            .llm_tone
            .lock()
            .map(|t| t.as_str().to_string())
            .unwrap_or_default();
        let input_gain = f32::from_bits(st.input_gain.load(std::sync::atomic::Ordering::Relaxed));

        let metadata = serde_json::json!({
            "timestamp": chrono::Local::now().to_rfc3339(),
            "device": device_name,
            "sample_rate": sample_rate,
            "raw_samples": buf_len_samples,
            "peak_amplitude": peak,
            "preprocessing": preprocessing,
            "input_gain": input_gain,
            "stt_mode": stt_mode,
            "provider": if stt_mode == "local" { &local_model_filename } else { &api_url },
            "model": if stt_mode == "local" { &local_model_filename } else { &api_model },
            "language": language,
            "llm_style": llm_style,
            "llm_tone": llm_tone,
            "transcript": transcript_text.unwrap_or(""),
            "error": transcript_err.as_deref().unwrap_or(""),
            "duration_secs": buf_len_samples as f64 / sample_rate as f64,
        });
        let meta_json = serde_json::to_string_pretty(&metadata).unwrap_or_default();
        let _ = std::fs::write(dir.join("metadata.json"), &meta_json);
        log("[Debug] Saved metadata.json");
    }

    match transcript {
        Ok(text) => {
            // Apply filler removal if enabled
            let filler_enabled = st
                .filler_removal_enabled
                .lock()
                .map(|f| *f)
                .unwrap_or(false);
            let text = if filler_enabled {
                let cleaned = crate::filler::remove_fillers(&text, &language);
                if cleaned != text {
                    log(&format!(
                        "[StopRec] Filler removal: {} chars → {} chars",
                        text.len(),
                        cleaned.len()
                    ));
                }
                cleaned
            } else {
                text
            };

            let preview: &str = if text.len() > 200 {
                match text.char_indices().nth(200) {
                    Some((idx, _)) => &text[..idx],
                    None => &text,
                }
            } else {
                &text
            };
            log(&format!(
                "[StopRec] Final transcript ({} chars, mode={}): {:?}",
                text.len(),
                stt_mode,
                preview
            ));

            // Update stats: word count from transcript, duration from audio samples
            let speaking_secs = buf_len_samples as f64 / sample_rate as f64;
            let words = text.split_whitespace().count() as c_int;
            dimmy_update_stats(words, speaking_secs);

            // Telemetry: transcription.completed (success path).
            let processing_ms = transcribe_start.elapsed().as_millis() as u64;
            let mode_static: &'static str = if stt_mode == "local" {
                "local"
            } else {
                "cloud"
            };
            // The engine that actually RAN, not the configured one: when the
            // chosen backend has no model on disk `effective_local_backend`
            // falls back to whisper, and reporting the configured name would
            // credit Parakeet with a whisper transcription.
            let provider_static: &'static str = if stt_mode == "local" {
                crate::telemetry::sanitize::local_provider(&local_stt_backend)
            } else {
                crate::telemetry::sanitize::provider_from_url(&api_url)
            };
            let llm_enabled_now = st.llm_enabled.lock().map(|e| *e).unwrap_or(false);
            // local_backend categorical: "whisper" | "parakeet" | "qwen" | "whistle" | "" when cloud.
            let local_backend_static: &'static str = if stt_mode == "local" {
                crate::telemetry::sanitize::local_backend_tag(&local_stt_backend)
            } else {
                ""
            };
            crate::telemetry::track(crate::telemetry::Event::TranscriptionCompleted {
                mode: mode_static,
                provider: provider_static,
                local_backend: local_backend_static,
                // Hotkey-driven dictation path — this is the only emit
                // site on the dictation flow. File-load + meeting emit
                // their own dedicated events.
                entry_point: "hotkey",
                audio_secs: speaking_secs,
                processing_ms,
                word_count: words.max(0) as u32,
                language: language.clone(),
                success: true,
                had_filler_removal: filler_enabled,
                had_llm: llm_enabled_now,
                engine: DICTATION_ENGINE.lock().map(|e| *e).unwrap_or("batch"),
            });
            TRANSCRIBE_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

            // Auto-save to history (v2 path: include app context +
            // current LLM style/translation so the History UI can
            // group by app and show what rewrite ran). The enhanced
            // text isn't known at this point — the LLM call happens
            // after `dimmy_stop_recording` returns. Caller (C# /
            // Swift) is expected to follow up with `dimmy_history_
            // update_enhanced(id, text)` once the LLM finishes.
            if !text.trim().is_empty() {
                if let Ok(guard) = st.history_store.lock() {
                    if let Some(ref store) = *guard {
                        let lang = st.language.lock().map(|l| l.clone()).unwrap_or_default();
                        let lang = if lang.is_empty() {
                            "en".to_string()
                        } else {
                            lang
                        };
                        let app_ctx = st
                            .current_app_context
                            .lock()
                            .map(|c| c.clone())
                            .unwrap_or_default();
                        let llm_style_str = st
                            .llm_style
                            .lock()
                            .map(|s| s.as_str().to_string())
                            .unwrap_or_default();
                        let llm_translate = st
                            .llm_translate_to
                            .lock()
                            .map(|t| t.clone())
                            .unwrap_or_default();
                        let meta = crate::history::SaveMetadata {
                            enhanced_text: None,
                            audio_path: None,
                            app_process_name: if app_ctx.process_name.is_empty() {
                                None
                            } else {
                                Some(app_ctx.process_name.as_str())
                            },
                            app_bundle_id: if app_ctx.bundle_id.is_empty() {
                                None
                            } else {
                                Some(app_ctx.bundle_id.as_str())
                            },
                            llm_style: if llm_style_str.is_empty() {
                                None
                            } else {
                                Some(llm_style_str.as_str())
                            },
                            llm_translate_to: if llm_translate.is_empty() {
                                None
                            } else {
                                Some(llm_translate.as_str())
                            },
                            size_bytes: 0,
                        };
                        if let Ok(id) = store.save_v2(&text, &lang, speaking_secs, meta) {
                            // Audio retention is opt-in. When on, save
                            // a 16 kHz mono int16 WAV next to the row
                            // and link it. Keep the WAV write off the
                            // critical path of the user's paste — it's
                            // best-effort and any failure is logged but
                            // doesn't fail the transcription.
                            let save_audio =
                                st.save_audio_in_history.lock().map(|b| *b).unwrap_or(false);
                            if save_audio {
                                if let Some(audio_dir) = crate::history_audio_dir() {
                                    let _ = std::fs::create_dir_all(&audio_dir);
                                    let wav_path = audio_dir.join(format!("{}.wav", id));
                                    let pcm_16k = if sample_rate == 16_000 {
                                        raw_samples_for_history.clone()
                                    } else {
                                        crate::preprocess::downsample_to_16k(
                                            &raw_samples_for_history,
                                            sample_rate,
                                        )
                                    };
                                    match write_pcm_as_wav_16k_mono_int16(&wav_path, &pcm_16k) {
                                        Ok(size) => {
                                            let _ = store.update_audio(
                                                id,
                                                &wav_path.to_string_lossy(),
                                                size,
                                            );
                                            log(&format!(
                                                "[History] saved audio for row #{} to {:?} ({} bytes)",
                                                id, wav_path, size
                                            ));
                                        }
                                        Err(e) => {
                                            log(&format!(
                                                "[History] WAV save failed for row #{}: {}",
                                                id, e
                                            ));
                                            crate::telemetry::report(
                                                crate::telemetry::Subsystem::History,
                                                "wav_save_failed",
                                                "",
                                                "",
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            emit_event("transcript_ready", &transcript_ready_payload(&text));
            write_to_buf(&text, out_buf, buf_len)
        }
        Err(e) => {
            let err_msg = format!("{}", e);
            // Write the actual error to dimmy.log so failures don't go
            // silent. Truncate to 300 chars per CLAUDE.md "error bodies
            // ≤ 200 chars" rule (with slack for the prefix). The
            // upstream `TranscribeError::Display` already strips the
            // response body before this point, so no secret leak.
            // Burned 2026-05-15 — Groq decommissioned the
            // distil-whisper-large-v3-en model and Dimmy emitted only
            // `transcription.failed` telemetry without the body, so
            // the user had no way to find out why dictation broke.
            let truncated = if err_msg.len() > 300 {
                format!("{}…", crate::truncate_utf8(&err_msg, 300))
            } else {
                err_msg.clone()
            };
            log(&format!(
                "[STT] {} transcription failed: {}",
                if stt_mode == "local" {
                    "local"
                } else {
                    "cloud"
                },
                truncated
            ));
            // The Api Display intentionally redacts the response body
            // (privacy choke point for telemetry) — but the STT body is
            // api-key-scrubbed and 200-char truncated at the call site
            // and names the CAUSE (invalid key, decommissioned model).
            // Log it here like the Deepgram path already does, or a bare
            // "HTTP 403" is undiagnosable from dimmy.log. Burned
            // 2026-07-04: four Groq 403s in a row, no way to tell why.
            let http_status = if let crate::error::TranscribeError::Api { status, body } = &e {
                log(&format!("[STT] http {} body={}", status, body));
                Some(*status)
            } else {
                None
            };

            let mode_static: &'static str = if stt_mode == "local" {
                "local"
            } else {
                "cloud"
            };
            // Named per engine, same as the success path: `transcription.failed`
            // carries no `local_backend`, so without this a failing Parakeet
            // was indistinguishable from a failing whisper.
            let provider_static: &'static str = if stt_mode == "local" {
                crate::telemetry::sanitize::local_provider(&local_stt_backend)
            } else {
                crate::telemetry::sanitize::provider_from_url(&api_url)
            };
            // Pass the real HTTP status so 401/403 buckets as "auth",
            // 429 as "rate_limit", etc. — with None every HTTP failure
            // fell through to the message-keyword fallback.
            let category = crate::telemetry::sanitize::error_category(&err_msg, http_status);

            // Structured failure event: hosts show a system toast for
            // events carrying `source` (message-only `error` events
            // stay pill-only — e.g. "No speech detected"). The pill
            // flash alone proved invisible: 2026-07-04 the user retried
            // a failing command 4x without ever seeing the reason.
            emit_event(
                "error",
                &stt_error_event_payload(&err_msg, provider_static, category),
            );

            // Telemetry: transcription.failed + Sentry mirror.
            crate::telemetry::track(crate::telemetry::Event::TranscriptionFailed {
                mode: mode_static,
                provider: provider_static,
                error_category: category,
            });
            crate::telemetry::report(
                crate::telemetry::Subsystem::Stt,
                category,
                provider_static,
                &err_msg,
            );

            write_to_buf("", out_buf, buf_len)
        }
    }
}

/// JSON string escaper for event payloads built with `format!`.
/// Everything the JSON grammar forbids raw inside a string: backslash,
/// quote, and control characters (transcripts can contain newlines;
/// error messages can contain Windows paths). serde_json-built
/// payloads don't need this — it exists for the simple sites that
/// interpolate ONE string into a fixed shape. Naive quote-only
/// escaping shipped an invalid-JSON class: a backslash or newline in
/// the text silently killed the event at the host's JSON parser.
fn json_escape_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

/// `{"message":"<escaped>"}` — the message-only `error` event shape
/// every host already parses. Single builder so no call site can
/// regress to unescaped interpolation.
fn message_error_payload(message: &str) -> String {
    format!(r#"{{"message":"{}"}}"#, json_escape_str(message))
}

/// `{"text":"<escaped>"}` for `transcript_ready`.
fn transcript_ready_payload(text: &str) -> String {
    format!(r#"{{"text":"{}"}}"#, json_escape_str(text))
}

/// Build the structured `error` event payload for an STT failure.
/// `source`/`provider`/`category` are categorical (host uses them to
/// pick a toast + hint); `message` is the redacted Display string
/// (never the response body).
fn stt_error_event_payload(message: &str, provider: &str, category: &str) -> String {
    error_event_payload("stt", message, provider, category)
}

/// The structured `error` payload every host turns into a system toast.
///
/// `source` is what decides whether the user sees anything at all: a
/// message-only `error` event flashes the pill and vanishes, which is
/// how four Groq 403s in a row went unexplained on 2026-07-04. The STT
/// path was given a `source` after that; the LLM path was not, so the
/// Groq 413s of 2026-08-27 repeated the exact same silence one leg
/// further down the pipeline.
fn error_event_payload(source: &str, message: &str, provider: &str, category: &str) -> String {
    format!(
        r#"{{"message":"{}","source":"{}","provider":"{}","category":"{}"}}"#,
        json_escape_str(message),
        source,
        provider,
        category
    )
}

/// HTTP status behind an LLM error, when there was one.
///
/// Lets the failure be categorised by status rather than by grepping the
/// Display text, which is what `error_category(msg, None)` was reduced to
/// — it filed every HTTP failure of the LLM leg under "unknown".
fn llm_http_status(err: &crate::error::LlmError) -> Option<u16> {
    match err {
        crate::error::LlmError::Api { status, .. } => Some(*status),
        _ => None,
    }
}

/// The Sentry kind of an LLM failure. A subscription CLI that exits
/// non-zero comes back as `LlmError::Api` with the EXIT CODE in `status`,
/// so it read as "HTTP 1" / `client_error` in Sentry: three issues nobody
/// could act on (RUST-N/S/T). No HTTP status is below 100.
fn llm_report_kind(err: &crate::error::LlmError, category: &'static str) -> &'static str {
    match err {
        crate::error::LlmError::Api { status, .. } if *status < 100 => "cli_exit",
        _ => category,
    }
}

/// Cancel recording without transcribing.
#[no_mangle]
pub extern "C" fn dimmy_cancel_recording() {
    let st = state();

    // Esc during a meeting used to send AudioCommand::Stop and clear the
    // buffer under the meeting's worker: cancel is a dictation's only.
    if crate::capture::meeting_holds() {
        log("[Cancel] a meeting holds the capture — nothing to cancel");
        return;
    }
    // The session machine follows the core's cancel too (a no-op when the
    // host already said Cancel or Discard).
    crate::dictation_session::input(crate::dictation_session::Input::Cancel);

    // Compute audio_secs BEFORE clearing, for the telemetry event.
    let sample_rate = st.audio_sample_rate.lock().map(|s| *s).unwrap_or(16_000);
    let audio_secs = st
        .audio_buffer
        .lock()
        .map(|b| b.len() as f64 / sample_rate.max(1) as f64)
        .unwrap_or(0.0);

    let _ = st.audio_tx.lock().map(|tx| tx.send(AudioCommand::Stop));
    if let Ok(mut r) = st.recording.lock() {
        *r = false;
    }
    if let Ok(mut b) = st.audio_buffer.lock() {
        b.clear();
    }
    // If a chunked transcriber was running, signal it and discard
    // its output — `stop()` joins the worker thread cleanly. Without
    // this drop the thread keeps running on a now-empty buffer.
    if let Some(ct) = CHUNKED.lock().ok().and_then(|mut slot| slot.take()) {
        let _ = ct.stop();
    }
    // The realtime streamer too (Nemotron, Deepgram, OpenAI): left running it
    // kept transcribing the mic into every later dictation.
    DICTATION_GEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    retire_streamer();
    let cancelled = crate::capture::owner();
    crate::capture::release_dictation();
    emit_event("recording_cancelled", "{}");
    if let crate::capture::Owner::Dictation { id } = cancelled {
        emit_dictation_phase("idle", id);
    }

    crate::telemetry::track(crate::telemetry::Event::TranscriptionCancelled { audio_secs });
}

// ── Config ──────────────────────────────────────────────────────────

/// Get full config as JSON string. Returns length written, or -1 on error.
#[no_mangle]
pub extern "C" fn dimmy_get_config_json(out_buf: *mut c_char, buf_len: c_int) -> c_int {
    let st = state();
    let use_kr = st.use_keyring.lock().map(|k| *k).unwrap_or(false);

    // Build config JSON for native UI consumers
    let has_stt_key = st.api_key.lock().map(|k| k.is_some()).unwrap_or(false);
    let has_llm_key = st.llm_api_key.lock().map(|k| k.is_some()).unwrap_or(false);

    let mut json = serde_json::json!({
        "has_key": has_stt_key,
        "api_url": *st.api_url.lock().unwrap_or_else(|e| e.into_inner()),
        "api_model": *st.api_model.lock().unwrap_or_else(|e| e.into_inner()),
        "language": *st.language.lock().unwrap_or_else(|e| e.into_inner()),
        "prompt": *st.prompt.lock().unwrap_or_else(|e| e.into_inner()),
        "user_dict": st.user_dict.lock().map(|d| d.clone()).unwrap_or_default(),
        "shortcut_mode": *st.shortcut_mode.lock().unwrap_or_else(|e| e.into_inner()),
        "shortcut": *st.shortcut.lock().unwrap_or_else(|e| e.into_inner()),
        "selected_device": *st.selected_device.lock().unwrap_or_else(|e| e.into_inner()),
        // CACHED, never a live HAL call: this getter runs on hot paths
        // (post-meeting recap model pick) where a live CoreAudio
        // enumeration can wedge forever against in-flight stream/tap
        // teardown on macOS 26.x — froze every >10-min meeting recap
        // (burned 2026-07-03). Seeded at init; refreshed by the
        // user-driven dimmy_list_devices_json / list_input_devices calls.
        "devices": crate::audio::cached_input_devices(),
        "llm_enabled": *st.llm_enabled.lock().unwrap_or_else(|e| e.into_inner()),
        "llm_style": st.llm_style.lock().map(|s| s.as_str().to_string()).unwrap_or_default(),
        "llm_tone": st.llm_tone.lock().map(|t| t.as_str().to_string()).unwrap_or_default(),
        "llm_custom_prompt": *st.llm_custom_prompt.lock().unwrap_or_else(|e| e.into_inner()),
        "llm_translate_to": *st.llm_translate_to.lock().unwrap_or_else(|e| e.into_inner()),
        "llm_api_url": *st.llm_api_url.lock().unwrap_or_else(|e| e.into_inner()),
        "llm_api_model": *st.llm_api_model.lock().unwrap_or_else(|e| e.into_inner()),
        "llm_use_same_key": *st.llm_use_same_key.lock().unwrap_or_else(|e| e.into_inner()),
        "llm_auth_method": st.llm_auth_method.lock().map(|s| s.clone()).unwrap_or_else(|_| "api_key".to_string()),
        "recap_auth_method": st.recap_auth_method.lock().map(|s| s.clone()).unwrap_or_default(),
        "recap_use_same_key": *st.recap_use_same_key.lock().unwrap_or_else(|e| e.into_inner()),
        "has_anthropic_recap_key": st.key_store.has_key(KeyringScope::Recap(Provider::Anthropic), use_kr),
        "has_openai_recap_key": st.key_store.has_key(KeyringScope::Recap(Provider::OpenAI), use_kr),
        "has_gemini_recap_key": st.key_store.has_key(KeyringScope::Recap(Provider::Gemini), use_kr),
        "has_groq_recap_key": st.key_store.has_key(KeyringScope::Recap(Provider::Groq), use_kr),
        "has_openrouter_recap_key": st.key_store.has_key(KeyringScope::Recap(Provider::OpenRouter), use_kr),
        "has_fireworks_recap_key": st.key_store.has_key(KeyringScope::Recap(Provider::Fireworks), use_kr),
        "has_together_recap_key": st.key_store.has_key(KeyringScope::Recap(Provider::Together), use_kr),
        "has_custom_recap_key": st.key_store.has_key(KeyringScope::Recap(Provider::Custom), use_kr),
        "has_llm_key": has_llm_key,
        "llm_log_enabled": *st.llm_log_enabled.lock().unwrap_or_else(|e| e.into_inner()),
        "recap_model_override": st.recap_model_override.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        "chunk_streaming_enabled": *st.chunk_streaming_enabled.lock().unwrap_or_else(|e| e.into_inner()),
        "streaming_dictation": *st.streaming_dictation.lock().unwrap_or_else(|e| e.into_inner()),
        "gemini_cli_enabled": *st.gemini_cli_enabled.lock().unwrap_or_else(|e| e.into_inner()),
        "telegram_enabled": *st.telegram_enabled.lock().unwrap_or_else(|e| e.into_inner()),
        "telegram_auto_process": *st.telegram_auto_process.lock().unwrap_or_else(|e| e.into_inner()),
        "preprocessing_enabled": *st.preprocessing_enabled.lock().unwrap_or_else(|e| e.into_inner()),
        "audio_debug_enabled": *st.audio_debug_enabled.lock().unwrap_or_else(|e| e.into_inner()),
        "ggml_debug_logging": *st.ggml_debug_logging.lock().unwrap_or_else(|e| e.into_inner()),
        "use_keyring": use_kr,
        "stt_mode": *st.stt_mode.lock().unwrap_or_else(|e| e.into_inner()),
        "local_model": *st.local_model.lock().unwrap_or_else(|e| e.into_inner()),
        "local_stt_backend": *st.local_stt_backend.lock().unwrap_or_else(|e| e.into_inner()),
        "qwen_asr_model": *st.qwen_asr_model.lock().unwrap_or_else(|e| e.into_inner()),
        "nemotron_model": *st.nemotron_model.lock().unwrap_or_else(|e| e.into_inner()),
        "live_captions_enabled": *st.live_captions_enabled.lock().unwrap_or_else(|e| e.into_inner()),
        "call_detect_enabled": *st.call_detect_enabled.lock().unwrap_or_else(|e| e.into_inner()),
        "call_detect_auto_record": *st.call_detect_auto_record.lock().unwrap_or_else(|e| e.into_inner()),
        "call_detect_excluded_apps": st.call_detect_excluded_apps.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        "call_detect_cooldown_secs": *st.call_detect_cooldown_secs.lock().unwrap_or_else(|e| e.into_inner()),
        "call_detect_min_active_secs": *st.call_detect_min_active_secs.lock().unwrap_or_else(|e| e.into_inner()),
        "call_detect_timeout_cooldown_secs": *st.call_detect_timeout_cooldown_secs.lock().unwrap_or_else(|e| e.into_inner()),
        "filler_removal_enabled": *st.filler_removal_enabled.lock().unwrap_or_else(|e| e.into_inner()),
        "llm_mode": *st.llm_mode.lock().unwrap_or_else(|e| e.into_inner()),
        "local_llm_model": *st.local_llm_model.lock().unwrap_or_else(|e| e.into_inner()),
        "border_style": *st.border_style.lock().unwrap_or_else(|e| e.into_inner()),
        "waveform_style": *st.waveform_style.lock().unwrap_or_else(|e| e.into_inner()),
        "overlay_position": *st.overlay_position.lock().unwrap_or_else(|e| e.into_inner()),
        "keep_in_clipboard": *st.keep_in_clipboard.lock().unwrap_or_else(|e| e.into_inner()),
        "input_gain": f32::from_bits(st.input_gain.load(std::sync::atomic::Ordering::Relaxed)),
        "audio_source": st.audio_source.lock().map(|s| s.clone()).unwrap_or_else(|_| "mic".to_string()),
        "stats_total_words": *st.stats_total_words.lock().unwrap_or_else(|e| e.into_inner()),
        "stats_total_speaking_secs": *st.stats_total_speaking_secs.lock().unwrap_or_else(|e| e.into_inner()),
        // Per-provider key flags — historically STT-scope only but now
        // OR'd across every applicable scope (STT + LLM + Recap) for the
        // vendor. Rationale: the Providers card writes one key per
        // vendor into ALL scopes at once (since PR-99), and the
        // dispatchers fall back across scopes for the same vendor
        // (`dimmy_process_with_llm` LLM→STT, see below for STT→LLM/Recap)
        // — so "any scope has a key" is the only consistent answer to
        // "is this provider connected?". Without this, a user whose
        // partial keystore state has Gemini only in LLM scope saw
        // Providers say "Connected" (which OR's) but Voice say "Not
        // connected" (which checked STT alone), reported 2026-06-20.
        // Deepgram is STT-only (no LLM URL), so its flag is unchanged.
        "has_groq_key": has_any_scope_key(&st.key_store, Provider::Groq, use_kr),
        "has_openai_key": has_any_scope_key(&st.key_store, Provider::OpenAI, use_kr),
        "has_openrouter_key": has_any_scope_key(&st.key_store, Provider::OpenRouter, use_kr),
        "has_gemini_key": has_any_scope_key(&st.key_store, Provider::Gemini, use_kr),
        "has_deepgram_key": st.key_store.has_key(KeyringScope::Stt(Provider::Deepgram), use_kr),
        "has_fireworks_key": has_any_scope_key(&st.key_store, Provider::Fireworks, use_kr),
        "has_together_key": has_any_scope_key(&st.key_store, Provider::Together, use_kr),
        "has_custom_key": st.key_store.has_key(KeyringScope::Stt(Provider::Custom), use_kr),
        // Per-LLM-provider key flags. Mirror of the STT block above so
        // the UI can refresh the green-check on a provider dropdown
        // change without first persisting config (which would force a
        // round-trip + redraw with stale state).
        "has_groq_llm_key": st.key_store.has_key(KeyringScope::Llm(Provider::Groq), use_kr),
        "has_openai_llm_key": st.key_store.has_key(KeyringScope::Llm(Provider::OpenAI), use_kr),
        "has_anthropic_llm_key": st.key_store.has_key(KeyringScope::Llm(Provider::Anthropic), use_kr),
        "has_gemini_llm_key": st.key_store.has_key(KeyringScope::Llm(Provider::Gemini), use_kr),
        "has_openrouter_llm_key": st.key_store.has_key(KeyringScope::Llm(Provider::OpenRouter), use_kr),
        "has_fireworks_llm_key": st.key_store.has_key(KeyringScope::Llm(Provider::Fireworks), use_kr),
        "has_together_llm_key": st.key_store.has_key(KeyringScope::Llm(Provider::Together), use_kr),
        "has_custom_llm_key": st.key_store.has_key(KeyringScope::Llm(Provider::Custom), use_kr),
    });

    // Kimi Code key flags, outside json! for the same recursion limit.
    json["has_kimi_key"] = has_any_scope_key(&st.key_store, Provider::Kimi, use_kr).into();
    json["has_kimi_llm_key"] = st
        .key_store
        .has_key(KeyringScope::Llm(Provider::Kimi), use_kr)
        .into();
    json["has_kimi_recap_key"] = st
        .key_store
        .has_key(KeyringScope::Recap(Provider::Kimi), use_kr)
        .into();

    // app_rules added outside the json! macro — including it inline pushes
    // the macro past its expansion-recursion limit (the json! macro is
    // recursive and we've accreted ~50 fields). Mutate the Value directly.
    if let Ok(rules) = st.app_rules.lock() {
        if let Ok(v) = serde_json::to_value(&*rules) {
            json["app_rules"] = v;
        }
    }

    // v2 retention + auto-recap fields. Same workaround as app_rules
    // above — the json! macro is already past its expansion budget,
    // so these are mutated onto the Value after the fact. Without
    // this block the Mac UI's Privacy → "Save audio" toggle and the
    // Advanced → auto-recap stepper round-trip to disk fine but
    // appear reverted on the next read because the getter omits them.
    if let Ok(b) = st.save_audio_in_history.lock() {
        json["save_audio_in_history"] = serde_json::Value::Bool(*b);
    }
    if let Ok(n) = st.history_audio_keep_days.lock() {
        json["history_audio_keep_days"] = serde_json::Value::from(*n);
    }
    if let Ok(n) = st.history_audio_max_mb.lock() {
        json["history_audio_max_mb"] = serde_json::Value::from(*n);
    }
    if let Ok(b) = st.meeting_generate_recap.lock() {
        json["meeting_generate_recap"] = serde_json::Value::from(*b);
    }
    if let Ok(b) = st.diarization_enabled.lock() {
        json["diarization_enabled"] = serde_json::Value::from(*b);
    }
    if let Ok(n) = st.auto_recap_threshold_secs.lock() {
        json["auto_recap_threshold_secs"] = serde_json::Value::from(*n);
    }

    // Per-provider LLM key flags — same recursion-limit reason as app_rules
    // above. These drive the green ✓ badge in Settings when the user picks
    // a provider in the dropdown, before they hit Save. Without them the
    // C# layer can't tell whether switching to Anthropic would surface a
    // stored key or require typing a fresh one.
    json["has_llm_groq_key"] = st
        .key_store
        .has_key(KeyringScope::Llm(Provider::Groq), use_kr)
        .into();
    json["has_llm_openai_key"] = st
        .key_store
        .has_key(KeyringScope::Llm(Provider::OpenAI), use_kr)
        .into();
    json["has_llm_anthropic_key"] = st
        .key_store
        .has_key(KeyringScope::Llm(Provider::Anthropic), use_kr)
        .into();
    json["has_llm_gemini_key"] = st
        .key_store
        .has_key(KeyringScope::Llm(Provider::Gemini), use_kr)
        .into();
    json["has_llm_openrouter_key"] = st
        .key_store
        .has_key(KeyringScope::Llm(Provider::OpenRouter), use_kr)
        .into();
    json["has_llm_custom_key"] = st
        .key_store
        .has_key(KeyringScope::Llm(Provider::Custom), use_kr)
        .into();
    // Notion integration token presence — drives the "Connected /
    // Not connected" status indicator on the Notion settings page.
    // Token value itself is NEVER round-tripped via config.
    json["has_notion_token"] = st
        .key_store
        .has_key(KeyringScope::NotionToken, use_kr)
        .into();
    // Notion target — surfaced for the picker to show "Recaps will
    // land in: <title>" status text, and so the C# VM can drive the
    // "you haven't picked a target yet" hint.
    json["notion_target_id"] = st
        .notion_target_id
        .lock()
        .map(|s| s.clone())
        .unwrap_or_default()
        .into();
    json["notion_target_kind"] = st
        .notion_target_kind
        .lock()
        .map(|s| s.clone())
        .unwrap_or_default()
        .into();
    json["notion_target_title"] = st
        .notion_target_title
        .lock()
        .map(|s| s.clone())
        .unwrap_or_default()
        .into();
    json["notion_auto_send"] = st
        .notion_auto_send
        .lock()
        .map(|b| *b)
        .unwrap_or(false)
        .into();
    json["calendar_context_enabled"] = st
        .calendar_context_enabled
        .lock()
        .map(|b| *b)
        .unwrap_or(false)
        .into();
    json["confluence_site"] = st
        .confluence_site
        .lock()
        .map(|s| s.clone())
        .unwrap_or_default()
        .into();
    json["confluence_email"] = st
        .confluence_email
        .lock()
        .map(|s| s.clone())
        .unwrap_or_default()
        .into();
    json["confluence_space_id"] = st
        .confluence_space_id
        .lock()
        .map(|s| s.clone())
        .unwrap_or_default()
        .into();
    json["confluence_space_key"] = st
        .confluence_space_key
        .lock()
        .map(|s| s.clone())
        .unwrap_or_default()
        .into();
    json["confluence_space_name"] = st
        .confluence_space_name
        .lock()
        .map(|s| s.clone())
        .unwrap_or_default()
        .into();
    json["confluence_parent_id"] = st
        .confluence_parent_id
        .lock()
        .map(|s| s.clone())
        .unwrap_or_default()
        .into();
    json["confluence_auto_send"] = st
        .confluence_auto_send
        .lock()
        .map(|b| *b)
        .unwrap_or(false)
        .into();
    // Configured meeting storage override (raw value, empty = default).
    // The host UI reads the *effective* resolved dir via
    // `dimmy_meetings_dir`; this round-trips the user's setting so the
    // VM knows whether a custom dir is set.
    json["meeting_storage_path"] = st
        .meeting_storage_path
        .lock()
        .map(|s| s.clone())
        .unwrap_or_default()
        .into();
    json["analytics_consent"] = st
        .analytics_consent
        .lock()
        .map(|c| *c)
        .unwrap_or_default()
        .into();
    json["crash_reports_consent"] = st
        .crash_reports_consent
        .lock()
        .map(|c| *c)
        .unwrap_or_default()
        .into();
    json["terms_accepted_version"] = st
        .terms_accepted_version
        .lock()
        .map(|s| s.clone())
        .unwrap_or_default()
        .into();

    // Every persisted field, by construction: the hosts read the config only
    // through this getter. The keys built above win where both exist.
    let Ok(cfg) = crate::snapshot_config(st) else {
        return -1;
    };
    let obj = json.as_object_mut().expect("config json is an object");
    if let serde_json::Value::Object(persisted) = crate::config_to_json(&cfg) {
        for (key, value) in persisted {
            obj.entry(key).or_insert(value);
        }
    }

    let s = serde_json::to_string(&json).unwrap_or_else(|_| "{}".to_string());
    write_to_buf(&s, out_buf, buf_len)
}

/// Set config from JSON string. Returns 0=OK, -1=error.
/// # Safety
/// `json_ptr` must be a valid null-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_set_config_json(json_ptr: *const c_char) -> c_int {
    if json_ptr.is_null() {
        return -1;
    }
    let json_str = CStr::from_ptr(json_ptr);
    let json_str = match json_str.to_str() {
        Ok(s) => s,
        Err(_) => return -1,
    };

    let v: serde_json::Value = match serde_json::from_str(json_str) {
        Ok(v) => v,
        Err(_) => return -1,
    };

    let st = state();

    // ─── Snapshot config-trackable fields BEFORE apply ──────────────
    // Used after the apply block to diff and emit `config.*_changed`
    // PostHog events. Only the fields explicitly listed below feed
    // analytics; others (prompt text, custom shortcut string, …) are
    // intentionally NOT tracked because their content can include user
    // language and we want to keep PostHog payloads PII-free.
    let prev_stt_mode: String = st.stt_mode.lock().map(|m| m.clone()).unwrap_or_default();
    let prev_api_url: String = st.api_url.lock().map(|u| u.clone()).unwrap_or_default();
    let prev_llm_api_url: String = st.llm_api_url.lock().map(|u| u.clone()).unwrap_or_default();
    let prev_llm_enabled: bool = st.llm_enabled.lock().map(|e| *e).unwrap_or(false);
    let prev_llm_style: &'static str = st.llm_style.lock().map(|s| s.as_str()).unwrap_or("default");
    let prev_preprocessing: bool = st.preprocessing_enabled.lock().map(|p| *p).unwrap_or(false);
    let prev_input_gain = f32::from_bits(st.input_gain.load(std::sync::atomic::Ordering::Relaxed));

    let use_kr = st.use_keyring.lock().map(|k| *k).unwrap_or(false);

    // Apply each field if present
    if let Some(s) = v["api_url"].as_str() {
        if let Ok(mut u) = st.api_url.lock() {
            *u = s.to_string();
        }
    }
    if let Some(s) = v["api_model"].as_str() {
        if let Ok(mut m) = st.api_model.lock() {
            *m = s.to_string();
        }
    }
    if let Some(s) = v["language"].as_str() {
        if let Ok(mut l) = st.language.lock() {
            *l = s.to_string();
        }
    }
    if let Some(s) = v["prompt"].as_str() {
        if let Ok(mut p) = st.prompt.lock() {
            *p = s.to_string();
        }
    }
    if let Some(arr) = v["user_dict"].as_array() {
        // Accept replacement of the full list (settings-page edit
        // flow). Add / remove single-word mutations also have a
        // dedicated FFI (dimmy_user_dict_add / _remove) for the
        // hotkey path so a 500-word dict doesn't get re-serialised
        // for every keystroke.
        let new_dict: Vec<String> = arr
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .filter(|s| !s.is_empty())
            .collect();
        if let Ok(mut d) = st.user_dict.lock() {
            *d = new_dict;
        }
    }
    if let Some(s) = v["shortcut_mode"].as_str() {
        if let Ok(mut m) = st.shortcut_mode.lock() {
            *m = s.to_string();
        }
    }
    if let Some(s) = v["shortcut"].as_str() {
        if crate::usable_shortcut(s) != s {
            crate::log(&format!(
                "[Config] shortcut {s:?} cannot be bound, keeping the current one"
            ));
        } else if let Ok(mut sh) = st.shortcut.lock() {
            *sh = s.to_string();
        }
    }
    if let Some(s) = v["selected_device"].as_str() {
        if let Ok(mut d) = st.selected_device.lock() {
            // Empty is "System default": no name stored, nothing to look up.
            *d = (!s.is_empty()).then(|| s.to_string());
        }
    }

    // API key
    if let Some(key) = v["api_key"].as_str() {
        if !key.is_empty() {
            let url = st.api_url.lock().map(|u| u.clone()).unwrap_or_default();
            let provider = Provider::from_url(&url);
            let _ = save_key_with_store(&st.key_store, KeyringScope::Stt(provider), key, use_kr);
            if let Ok(mut k) = st.api_key.lock() {
                *k = Some(key.to_string());
            }
            // Telemetry: provider-only, never the key value. Activation
            // signal — distinguishes "configured something" from "left
            // defaults".
            crate::telemetry::track(crate::telemetry::Event::FeatureApiKeySet {
                scope: "stt",
                provider: provider.as_str(),
            });
        }
    }

    // If api_url changed but no new key was provided, reload key from keystore.
    // Falls back across scopes (STT → LLM → Recap) for the same vendor so a
    // user whose Providers-save left the key only in LLM scope (legacy partial
    // state) still drives STT correctly — matches `has_any_scope_key` UI
    // semantics. See has_any_scope_key for rationale (2026-06-20).
    if v["api_url"].as_str().is_some() && v["api_key"].as_str().is_none() {
        let url = st.api_url.lock().map(|u| u.clone()).unwrap_or_default();
        let provider = Provider::from_url(&url);
        let reloaded =
            load_key_any_scope(&st.key_store, provider, KeyringScope::Stt(provider), use_kr);
        if let Ok(mut k) = st.api_key.lock() {
            *k = reloaded;
        }
    }

    // LLM fields
    if let Some(b) = v["llm_enabled"].as_bool() {
        if let Ok(mut e) = st.llm_enabled.lock() {
            *e = b;
        }
    }
    if let Some(s) = v["llm_style"].as_str() {
        if let Ok(mut style) = st.llm_style.lock() {
            *style = crate::llm::LlmStyle::from_str_lossy(s);
        }
    }
    if let Some(s) = v["llm_tone"].as_str() {
        if let Ok(mut tone) = st.llm_tone.lock() {
            *tone = crate::llm::LlmTone::from_str_lossy(s);
        }
    }
    if let Some(s) = v["llm_custom_prompt"].as_str() {
        if let Ok(mut p) = st.llm_custom_prompt.lock() {
            *p = s.to_string();
        }
    }
    if let Some(s) = v["llm_translate_to"].as_str() {
        if let Ok(mut t) = st.llm_translate_to.lock() {
            *t = s.to_string();
        }
    }
    if let Some(s) = v["llm_api_url"].as_str() {
        if let Ok(mut u) = st.llm_api_url.lock() {
            *u = s.to_string();
        }
    }
    if let Some(s) = v["llm_api_model"].as_str() {
        if let Ok(mut m) = st.llm_api_model.lock() {
            *m = s.to_string();
        }
    }
    if let Some(b) = v["llm_use_same_key"].as_bool() {
        if let Ok(mut k) = st.llm_use_same_key.lock() {
            *k = b;
        }
    }
    if let Some(s) = v["llm_auth_method"].as_str() {
        // Allow-list of accepted values so a malformed UI write
        // can't put the dispatcher into an undefined state.
        let normalized = match s {
            "api_key" | "subscription" => s,
            _ => "api_key",
        };
        if let Ok(mut m) = st.llm_auth_method.lock() {
            *m = normalized.to_string();
        }
    }
    if let Some(s) = v["recap_auth_method"].as_str() {
        // Empty string is a legitimate "inherit from llm_auth_method"
        // signal. Anything else must match the same allow-list as
        // the dictation knob.
        let normalized = match s {
            "" | "api_key" | "subscription" => s,
            _ => "",
        };
        if let Ok(mut m) = st.recap_auth_method.lock() {
            *m = normalized.to_string();
        }
    }
    if let Some(b) = v["recap_use_same_key"].as_bool() {
        if let Ok(mut m) = st.recap_use_same_key.lock() {
            *m = b;
        }
    }
    if let Some(key) = v["llm_api_key"].as_str() {
        if !key.is_empty() {
            let url = st.llm_api_url.lock().map(|u| u.clone()).unwrap_or_default();
            let provider = Provider::from_url(&url);
            let _ = save_key_with_store(&st.key_store, KeyringScope::Llm(provider), key, use_kr);
            if let Ok(mut k) = st.llm_api_key.lock() {
                *k = Some(key.to_string());
            }
            crate::telemetry::track(crate::telemetry::Event::FeatureApiKeySet {
                scope: "llm",
                provider: provider.as_str(),
            });
        }
    }
    // If llm_api_url changed but no new key was provided, reload key from keystore
    // for the new provider (fixes key loss when switching LLM providers)
    if v["llm_api_url"].as_str().is_some() && v["llm_api_key"].as_str().is_none() {
        let url = st.llm_api_url.lock().map(|u| u.clone()).unwrap_or_default();
        let provider = Provider::from_url(&url);
        let reloaded =
            crate::load_key_with_store(&st.key_store, KeyringScope::Llm(provider), use_kr);
        if let Ok(mut k) = st.llm_api_key.lock() {
            *k = reloaded;
        }
    }
    if let Some(b) = v["llm_log_enabled"].as_bool() {
        if let Ok(mut l) = st.llm_log_enabled.lock() {
            *l = b;
        }
    }
    if let Some(s) = v["recap_model_override"].as_str() {
        let changed = st
            .recap_model_override
            .lock()
            .map(|prev| prev.as_str() != s)
            .unwrap_or(false);
        if let Ok(mut slot) = st.recap_model_override.lock() {
            *slot = s.to_string();
        }
        log(&format!("[Config] recap_model_override set to {:?}", s));
        if changed {
            crate::telemetry::track(crate::telemetry::Event::ConfigRecapModelChanged {
                recap_model_bucket: crate::telemetry::sanitize::bucket_recap_model(s),
            });
        }
    }

    // Audio / appearance
    if let Some(b) = v["preprocessing_enabled"].as_bool() {
        if let Ok(mut p) = st.preprocessing_enabled.lock() {
            *p = b;
        }
    }
    if let Some(b) = v["chunk_streaming_enabled"].as_bool() {
        if let Ok(mut c) = st.chunk_streaming_enabled.lock() {
            *c = b;
        }
    }
    if let Some(b) = v["streaming_dictation"].as_bool() {
        if let Ok(mut c) = st.streaming_dictation.lock() {
            *c = b;
        }
    }
    if let Some(b) = v["gemini_cli_enabled"].as_bool() {
        if let Ok(mut c) = st.gemini_cli_enabled.lock() {
            *c = b;
        }
    }
    if let Some(b) = v["telegram_enabled"].as_bool() {
        if let Ok(mut c) = st.telegram_enabled.lock() {
            *c = b;
        }
        // Wire the toggle to the worker: start it (it self-checks credentials +
        // session) or stop it. Idempotent, so re-saving settings is a no-op.
        crate::telegram::set_enabled(b);
    }
    if let Some(b) = v["telegram_auto_process"].as_bool() {
        if let Ok(mut c) = st.telegram_auto_process.lock() {
            *c = b;
        }
    }
    if let Some(b) = v["audio_debug_enabled"].as_bool() {
        if let Ok(mut a) = st.audio_debug_enabled.lock() {
            *a = b;
        }
    }
    if let Some(b) = v["ggml_debug_logging"].as_bool() {
        if let Ok(mut g) = st.ggml_debug_logging.lock() {
            *g = b;
        }
        // Mirror to the lock-free atomic the gpu_diag trampoline reads.
        crate::gpu_diag::set_ggml_debug_enabled(b);
    }
    // Local STT fields
    if let Some(s) = v["stt_mode"].as_str() {
        // Allow-list (audit 2026-07-02): every consumer branches on exact
        // string equality ("local" vs everything-else-is-cloud), so a typo
        // like "locall" would silently flip the user to the WRONG backend
        // (the AUDIO-004 class). Coerce + WARN instead.
        let normalized = match s {
            "local" | "cloud" => s,
            _ => {
                log(&format!(
                    "[Config] WARN stt_mode '{}' not in {{local,cloud}} — coerced to 'cloud'",
                    s
                ));
                "cloud"
            }
        };
        if let Ok(mut m) = st.stt_mode.lock() {
            *m = normalized.to_string();
        }
    }
    if let Some(s) = v["local_model"].as_str() {
        let mut model_changed = false;
        if let Ok(mut m) = st.local_model.lock() {
            if *m != s {
                log(&format!(
                    "[LocalSTT] Model changed: {} → {}, clearing cache",
                    *m, s
                ));
                crate::local_stt::clear_model_cache();
                model_changed = true;
            }
            *m = s.to_string();
        }
        // Prepare the new model's Core ML encoder NOW. The only other
        // triggers are app launch and a bundle download, so picking a model
        // whose bundle was already on disk started nothing at all: the
        // encoder stayed unprepared until the next launch while the Settings
        // row showed a spinner and said macOS was preparing it. Reported
        // 2026-09-22 on large-v3 q8 — bundle present since 2026-09-11, no
        // preparation ever ran. No-op when there is nothing to prepare.
        if model_changed {
            crate::coreml_encoder::prepare_in_background(s);
        }
    }
    if let Some(s) = v["local_stt_backend"].as_str() {
        // Allow-list (audit 2026-07-02) — see stt_mode above.
        let normalized = match s {
            // A config written by a full build can reach a lean one. Coerce
            // rather than fail every chunk with "requires the cargo feature".
            "qwen" if !crate::qwen_asr::engine_available() => "whisper",
            "whistle" if !crate::whistle::engine_available() => "whisper",
            "nemotron" if !crate::nemotron::engine_available() => "whisper",
            "whisper" | "parakeet" | "qwen" | "whistle" | "nemotron" => s,
            _ => {
                log(&format!(
                    "[Config] WARN local_stt_backend '{}' not in {{whisper,parakeet,qwen,whistle,nemotron}} — coerced to 'whisper'",
                    s
                ));
                "whisper"
            }
        };
        if let Ok(mut m) = st.local_stt_backend.lock() {
            if *m != normalized {
                log(&format!(
                    "[LocalSTT] Backend changed: {} → {}",
                    *m, normalized
                ));
            }
            *m = normalized.to_string();
        }
    }
    if let Some(s) = v["qwen_asr_model"].as_str() {
        // Allow-list against the catalog: an unknown filename would be a
        // path we then try to load, and the failure would surface per chunk
        // instead of once, here.
        if crate::qwen_asr::find(s).is_some() {
            if let Ok(mut m) = st.qwen_asr_model.lock() {
                if *m != s {
                    log(&format!("[QwenASR] Model changed: {} → {}", *m, s));
                    crate::qwen_asr::clear_model_cache();
                }
                *m = s.to_string();
            }
        } else if !s.is_empty() {
            log(&format!(
                "[Config] WARN unknown qwen_asr_model '{}' — kept",
                s
            ));
        }
    }
    if let Some(s) = v["nemotron_model"].as_str() {
        if s == crate::nemotron::MODEL_CHOICE_Q8 || s == crate::nemotron::MODEL_CHOICE_F32 {
            if let Ok(mut m) = st.nemotron_model.lock() {
                *m = s.to_string();
            }
        } else if !s.is_empty() {
            log(&format!(
                "[Config] WARN unknown nemotron_model '{}' — kept",
                s
            ));
        }
    }
    if let Some(b) = v["live_captions_enabled"].as_bool() {
        if let Ok(mut f) = st.live_captions_enabled.lock() {
            *f = b;
        }
    }
    if let Some(b) = v["call_detect_enabled"].as_bool() {
        if let Ok(mut f) = st.call_detect_enabled.lock() {
            *f = b;
        }
    }
    if let Some(b) = v["call_detect_auto_record"].as_bool() {
        if let Ok(mut f) = st.call_detect_auto_record.lock() {
            *f = b;
        }
    }
    // Turning detection off turns auto-record off with it, in the saved
    // config and not just in the UI: a dead switch left on would start
    // recording calls by itself the day detection came back.
    {
        let detect = *st
            .call_detect_enabled
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Ok(mut f) = st.call_detect_auto_record.lock() {
            *f = crate::call_detector::auto_record_effective(detect, *f);
        }
    }
    if let Some(arr) = v["call_detect_excluded_apps"].as_array() {
        let parsed: Vec<String> = arr
            .iter()
            .filter_map(|x| x.as_str().map(|s| s.to_string()))
            .collect();
        if let Ok(mut f) = st.call_detect_excluded_apps.lock() {
            *f = parsed;
        }
    }
    if let Some(n) = v["call_detect_cooldown_secs"].as_u64() {
        if let Ok(mut f) = st.call_detect_cooldown_secs.lock() {
            *f = n as u32;
        }
    }
    if let Some(n) = v["call_detect_min_active_secs"].as_u64() {
        if let Ok(mut f) = st.call_detect_min_active_secs.lock() {
            *f = n as u32;
        }
    }
    if let Some(n) = v["call_detect_timeout_cooldown_secs"].as_u64() {
        if let Ok(mut f) = st.call_detect_timeout_cooldown_secs.lock() {
            *f = n as u32;
        }
    }
    if let Some(b) = v["save_audio_in_history"].as_bool() {
        if let Ok(mut f) = st.save_audio_in_history.lock() {
            *f = b;
        }
    }
    if let Some(n) = v["history_audio_keep_days"].as_u64() {
        if let Ok(mut f) = st.history_audio_keep_days.lock() {
            *f = n as u32;
        }
    }
    if let Some(n) = v["history_audio_max_mb"].as_u64() {
        if let Ok(mut f) = st.history_audio_max_mb.lock() {
            *f = n as u32;
        }
    }
    if let Some(n) = v["auto_recap_threshold_secs"].as_u64() {
        if let Ok(mut f) = st.auto_recap_threshold_secs.lock() {
            *f = n as u32;
        }
    }
    if let Some(b) = v["meeting_generate_recap"].as_bool() {
        if let Ok(mut f) = st.meeting_generate_recap.lock() {
            *f = b;
        }
    }
    if let Some(b) = v["diarization_enabled"].as_bool() {
        if let Ok(mut f) = st.diarization_enabled.lock() {
            *f = b;
        }
    }
    if let Some(b) = v["filler_removal_enabled"].as_bool() {
        if let Ok(mut f) = st.filler_removal_enabled.lock() {
            *f = b;
        }
    }
    // Local LLM fields
    if let Some(s) = v["llm_mode"].as_str() {
        // Allow-list (audit 2026-07-02) — see stt_mode above.
        let normalized = match s {
            "local" | "cloud" => s,
            _ => {
                log(&format!(
                    "[Config] WARN llm_mode '{}' not in {{local,cloud}} — coerced to 'cloud'",
                    s
                ));
                "cloud"
            }
        };
        if let Ok(mut m) = st.llm_mode.lock() {
            *m = normalized.to_string();
        }
    }
    if let Some(s) = v["local_llm_model"].as_str() {
        if let Ok(mut m) = st.local_llm_model.lock() {
            if *m != s {
                log(&format!(
                    "[LocalLLM] Model changed: {} → {}, clearing cache",
                    *m, s
                ));
                crate::local_llm::clear_llm_cache();
            }
            *m = s.to_string();
        }
    }
    // UI appearance fields (round-tripped for native frontends)
    let ui_defaults = crate::AppConfig::default();
    if v.get("border_style").is_some() {
        if let Ok(mut bs) = st.border_style.lock() {
            *bs = crate::non_empty_or(&v["border_style"], &ui_defaults.border_style);
        }
    }
    if v.get("waveform_style").is_some() {
        if let Ok(mut ws) = st.waveform_style.lock() {
            *ws = crate::non_empty_or(&v["waveform_style"], &ui_defaults.waveform_style);
        }
    }
    if v.get("overlay_position").is_some() {
        if let Ok(mut op) = st.overlay_position.lock() {
            *op = crate::non_empty_or(&v["overlay_position"], &ui_defaults.overlay_position);
        }
    }
    if let Some(b) = v["keep_in_clipboard"].as_bool() {
        if let Ok(mut kc) = st.keep_in_clipboard.lock() {
            *kc = b;
        }
    }
    if let Some(g) = v["input_gain"].as_f64() {
        let gain = (g as f32).clamp(0.0, 2.0);
        st.input_gain
            .store(gain.to_bits(), std::sync::atomic::Ordering::Relaxed);
        log(&format!("[Config] input_gain set to {:.2}", gain));
    }
    if let Some(g) = v["loopback_gain"].as_f64() {
        let gain = (g as f32).clamp(0.5, 4.0);
        st.loopback_gain
            .store(gain.to_bits(), std::sync::atomic::Ordering::Relaxed);
        log(&format!("[Config] loopback_gain set to {:.2}", gain));
    }
    if let Some(s) = v["meeting_chunk_secs"].as_f64() {
        let secs = (s as f32).clamp(5.0, 60.0);
        if let Ok(mut slot) = st.meeting_chunk_secs.lock() {
            *slot = secs;
        }
        log(&format!("[Config] meeting_chunk_secs set to {:.1}", secs));
    }
    if let Some(s) = v["terms_accepted_version"].as_str() {
        apply_terms_accepted_version(st, s);
    }
    // Only a real answer is applied: an absent key or null never turns an
    // answer back into "not asked".
    if let Some(yes) = v["analytics_consent"].as_bool() {
        crate::telemetry::set_enabled(yes);
        if let Ok(mut c) = st.analytics_consent.lock() {
            *c = Some(yes);
        }
    }
    if let Some(yes) = v["crash_reports_consent"].as_bool() {
        crate::telemetry::set_crash_enabled(yes);
        if let Ok(mut c) = st.crash_reports_consent.lock() {
            *c = Some(yes);
        }
    }
    // Meeting storage override. Identity-class field: the host UI omits
    // it from a normal full-config save when empty (else a transient
    // empty VM wipes the saved dir). An explicit "" here is the
    // "reset to default" signal. Stored verbatim; `meetings_dir()`
    // validates writability + falls back at resolve time.
    if let Some(s) = v["meeting_storage_path"].as_str() {
        if let Ok(mut slot) = st.meeting_storage_path.lock() {
            *slot = s.trim().to_string();
        }
        log(&format!(
            "[Config] meeting_storage_path set ({})",
            if s.trim().is_empty() {
                "cleared → default"
            } else {
                "custom dir"
            }
        ));
    }
    // Notion target / auto-send. UI writes here on the picker
    // confirmation + auto-send toggle. Token is NEVER round-tripped
    // via config JSON — it lives in the keystore (encrypted) and is
    // touched only via the dedicated dimmy_notion_set_token FFI.
    if let Some(s) = v["notion_target_id"].as_str() {
        if let Ok(mut slot) = st.notion_target_id.lock() {
            *slot = s.to_string();
        }
        log(&format!(
            "[Config] notion_target_id set ({})",
            if s.is_empty() { "cleared" } else { "set" }
        ));
    }
    if let Some(s) = v["notion_target_kind"].as_str() {
        let normalised = match s.to_ascii_lowercase().as_str() {
            "page" | "database" => s.to_ascii_lowercase(),
            _ => "page".to_string(),
        };
        if let Ok(mut slot) = st.notion_target_kind.lock() {
            *slot = normalised;
        }
    }
    if let Some(s) = v["notion_target_title"].as_str() {
        if let Ok(mut slot) = st.notion_target_title.lock() {
            *slot = s.to_string();
        }
    }
    // Confluence: same single-writer rule as Notion — the API TOKEN is
    // never carried in config JSON, only in the keystore via
    // dimmy_confluence_set_token. Everything here is non-secret.
    if let Some(s) = v["confluence_site"].as_str() {
        // Normalised on the way in so every later call, and the UI echo,
        // agree on one spelling of the host.
        let s = crate::confluence::normalize_site(s);
        if let Ok(mut slot) = st.confluence_site.lock() {
            *slot = s.clone();
        }
    }
    if let Some(s) = v["confluence_email"].as_str() {
        if let Ok(mut slot) = st.confluence_email.lock() {
            *slot = s.to_string();
        }
    }
    if let Some(s) = v["confluence_space_id"].as_str() {
        if let Ok(mut slot) = st.confluence_space_id.lock() {
            *slot = s.to_string();
        }
    }
    if let Some(s) = v["confluence_space_key"].as_str() {
        if let Ok(mut slot) = st.confluence_space_key.lock() {
            *slot = s.to_string();
        }
    }
    if let Some(s) = v["confluence_space_name"].as_str() {
        if let Ok(mut slot) = st.confluence_space_name.lock() {
            *slot = s.to_string();
        }
    }
    if let Some(s) = v["confluence_parent_id"].as_str() {
        if let Ok(mut slot) = st.confluence_parent_id.lock() {
            *slot = s.to_string();
        }
    }
    if let Some(b) = v["confluence_auto_send"].as_bool() {
        if let Ok(mut slot) = st.confluence_auto_send.lock() {
            *slot = b;
        }
        log(&format!("[Config] confluence_auto_send set to {}", b));
    }

    if let Some(b) = v["notion_auto_send"].as_bool() {
        if let Ok(mut slot) = st.notion_auto_send.lock() {
            *slot = b;
        }
        log(&format!("[Config] notion_auto_send set to {}", b));
    }
    if let Some(b) = v["calendar_context_enabled"].as_bool() {
        if let Ok(mut slot) = st.calendar_context_enabled.lock() {
            *slot = b;
        }
        log(&format!("[Config] calendar_context_enabled set to {}", b));
    }
    if let Some(s) = v["audio_source"].as_str() {
        let normalised = match s.to_ascii_lowercase().as_str() {
            "system" | "mix" | "mic" => s.to_ascii_lowercase(),
            _ => "mic".to_string(),
        };
        if let Ok(mut slot) = st.audio_source.lock() {
            *slot = normalised.clone();
        }
        log(&format!("[Config] audio_source set to {}", normalised));
    }
    if !v["app_rules"].is_null() {
        if let Ok(rules) =
            serde_json::from_value::<Vec<crate::app_rules::AppRule>>(v["app_rules"].clone())
        {
            if let Ok(mut slot) = st.app_rules.lock() {
                let count = rules.len();
                *slot = rules;
                log(&format!("[Config] app_rules set ({} rules)", count));
            }
        }
    }

    if let Some(b) = v["use_keyring"].as_bool() {
        let old = st.use_keyring.lock().map(|k| *k).unwrap_or(false);
        if b != old {
            let _ = st.key_store.migrate_keys(b);
            if let Ok(mut k) = st.use_keyring.lock() {
                *k = b;
            }
        }
    }

    // ─── Diff against pre-apply snapshot and emit telemetry ─────────
    // Best-effort: every track() is fire-and-forget and silently drops
    // when the user has disabled analytics or no API key was compiled
    // in. Provider changes are derived from URL deltas via Provider::
    // from_url so that we report a stable "groq" / "openai" / "anthropic"
    // tag rather than the raw URL (which may include user-custom paths
    // or self-hosted endpoints).
    {
        let new_stt_mode: String = st.stt_mode.lock().map(|m| m.clone()).unwrap_or_default();
        if new_stt_mode != prev_stt_mode {
            crate::telemetry::track(crate::telemetry::Event::ConfigSttModeChanged {
                mode: stt_mode_to_static(&new_stt_mode),
            });
        }

        let new_api_url: String = st.api_url.lock().map(|u| u.clone()).unwrap_or_default();
        let prev_provider = Provider::from_url(&prev_api_url);
        let new_provider = Provider::from_url(&new_api_url);
        if prev_provider != new_provider {
            crate::telemetry::track(crate::telemetry::Event::ConfigCloudProviderChanged {
                provider: new_provider.as_str(),
            });
        }

        // LLM provider change tracked under the same event with a
        // marker, since adding a new variant would churn the schema.
        let new_llm_api_url: String = st.llm_api_url.lock().map(|u| u.clone()).unwrap_or_default();
        let prev_llm_provider = Provider::from_url(&prev_llm_api_url);
        let new_llm_provider = Provider::from_url(&new_llm_api_url);
        if prev_llm_provider != new_llm_provider {
            crate::telemetry::track(crate::telemetry::Event::ConfigCloudProviderChanged {
                provider: new_llm_provider.as_str(),
            });
        }

        let new_llm_enabled: bool = st.llm_enabled.lock().map(|e| *e).unwrap_or(false);
        if new_llm_enabled != prev_llm_enabled {
            crate::telemetry::track(crate::telemetry::Event::ConfigLlmEnabledChanged {
                enabled: new_llm_enabled,
            });
        }

        let new_llm_style: &'static str =
            st.llm_style.lock().map(|s| s.as_str()).unwrap_or("default");
        if new_llm_style != prev_llm_style {
            crate::telemetry::track(crate::telemetry::Event::ConfigLlmStyleChanged {
                style: new_llm_style.to_string(),
            });
        }

        let new_preprocessing: bool = st.preprocessing_enabled.lock().map(|p| *p).unwrap_or(false);
        if new_preprocessing != prev_preprocessing {
            crate::telemetry::track(crate::telemetry::Event::ConfigPreprocessingChanged {
                enabled: new_preprocessing,
            });
        }

        let new_input_gain =
            f32::from_bits(st.input_gain.load(std::sync::atomic::Ordering::Relaxed));
        // Only emit if delta exceeds a perceptible threshold; the slider
        // ticks in 0.05 increments so 0.001 catches every real movement
        // while filtering Mutex/atomic round-trip noise.
        if (new_input_gain - prev_input_gain).abs() > 0.001 {
            crate::telemetry::track(crate::telemetry::Event::ConfigInputGainChanged {
                gain: new_input_gain,
            });
        }
    }

    // Save to disk
    if let Ok(cfg) = crate::snapshot_config(st) {
        save_config_file(&cfg);
    }

    0
}

/// Map a free-form `stt_mode` string (read from config / FFI) to the
/// stable analytics enum tag. Anything we don't recognise becomes
/// `"unknown"` so the dashboard can flag UI regressions cleanly.
fn stt_mode_to_static(s: &str) -> &'static str {
    match s {
        "local" => "local",
        "cloud" => "cloud",
        _ => "unknown",
    }
}

/// Returns the GPU backend that this binary was compiled with — the
/// *intended* path, not the runtime success/fallback. Used as a
/// stable property for `perf.gpu_status` and `error.gpu_crash` so
/// dashboards segment by build flavour. CUDA/Metal/Vulkan flags are
/// mutually exclusive in practice; the precedence below matches the
/// dominant real-world build targets per platform.
fn compiled_gpu_backend() -> &'static str {
    if cfg!(feature = "local-stt-cuda") || cfg!(feature = "local-llm-cuda") {
        "cuda"
    } else if cfg!(feature = "local-stt-metal") || cfg!(feature = "local-llm-metal") {
        "metal"
    } else if cfg!(feature = "local-stt-vulkan") || cfg!(feature = "local-llm-vulkan") {
        "vulkan"
    } else {
        "cpu"
    }
}

// ── GPU diagnostics ─────────────────────────────────────────────────

/// Read the current GPU known-bad marker. Returns a JSON document via the
/// caller-provided buffer. Fields:
/// - `known_bad` (bool): a recovered crash record exists on disk.
/// - `timestamp` (string|null): ISO-ish timestamp from the saved record.
/// - `context` (string|null): which call aborted (e.g. "whisper_load: …").
/// - `fingerprint_matches` (bool|null): true → driver looks unchanged since
///   the crash → GPU stays disabled. false → driver appears to have changed
///   → next launch will retry GPU. null when `known_bad` is false.
///
/// Writes the JSON body and returns its byte length, or -1 on error.
#[no_mangle]
pub extern "C" fn dimmy_gpu_get_status(out_buf: *mut c_char, buf_len: c_int) -> c_int {
    let json = match crate::gpu_health::read_known_bad() {
        None => serde_json::json!({
            "known_bad": false,
            "timestamp": null,
            "context": null,
            "fingerprint_matches": null,
        }),
        Some(record) => {
            let current = crate::gpu_diag::compute_driver_fingerprint();
            let matches = current == record.fingerprint;
            serde_json::json!({
                "known_bad": true,
                "timestamp": record.timestamp,
                "context": record.context,
                "fingerprint_matches": matches,
            })
        }
    };
    let s = serde_json::to_string(&json).unwrap_or_else(|_| "{}".to_string());
    write_to_buf(&s, out_buf, buf_len)
}

/// Remove the sticky GPU known-bad marker. After this call, the next process
/// launch will re-probe the GPU instead of forcing CPU. Within the current
/// process the GPU backend status is already cached in a `OnceLock`, so the
/// effect only takes hold after a restart — the UI must surface that.
///
/// Returns 0 on success.
#[no_mangle]
pub extern "C" fn dimmy_gpu_clear_known_bad() -> c_int {
    crate::gpu_health::clear_known_bad();
    log("[GPU] Known-bad marker cleared by user — GPU will be retried on next launch");
    0
}

// ── Audio ───────────────────────────────────────────────────────────

/// Samples in the 50 ms the level meters read. A fixed count was 50 ms only at
/// 16 kHz: capture runs at 48 kHz now, where it covered 17 ms of every 83 ms
/// sample and the bars jumped with whatever those 17 ms happened to hold.
fn amplitude_window(rate: u32) -> usize {
    (rate as usize / 20).max(1)
}

/// Get current microphone amplitude (0.0 - 1.0).
#[no_mangle]
pub extern "C" fn dimmy_get_amplitude() -> c_float {
    let st = match try_state() {
        Some(s) => s,
        None => return 0.0, // polled before init — silent zero, not a crash
    };
    let rate = st.audio_sample_rate.lock().map(|s| *s).unwrap_or(16_000);
    let buffer = match st.audio_buffer.lock() {
        Ok(b) => b,
        Err(_) => return 0.0,
    };
    if buffer.is_empty() {
        return 0.0;
    }
    // Peak amplitude of the last 50 ms.
    // Use fold that skips NaN/Inf samples defensively
    let start = buffer.len().saturating_sub(amplitude_window(rate));
    let peak = buffer[start..].iter().fold(0.0f32, |max, &s| {
        let abs = s.abs();
        if abs.is_finite() {
            max.max(abs)
        } else {
            max
        }
    });
    // clamp guarantees [0.0, 1.0]; NaN filtered in fold above
    peak.clamp(0.0, 1.0)
}

/// Peak amplitude of the SECONDARY audio buffer (the loopback / system
/// audio stream populated in Mix mode). Returns 0.0 when no Mix
/// recording is active or the buffer hasn't been fed yet. Used by the
/// meeting-window dual-band waveform to draw mic + system as separate
/// bands so the user can see both streams at a glance.
#[no_mangle]
pub extern "C" fn dimmy_get_loopback_amplitude() -> c_float {
    let st = match try_state() {
        Some(s) => s,
        None => return 0.0, // polled before init — silent zero, not a crash
    };
    let primary_rate = st.audio_sample_rate.lock().map(|s| *s).unwrap_or(16_000);
    let rate = crate::audio::secondary_sample_rate(primary_rate);
    let buffer = match st.audio_buffer_secondary.lock() {
        Ok(b) => b,
        Err(_) => return 0.0,
    };
    if buffer.is_empty() {
        return 0.0;
    }
    let start = buffer.len().saturating_sub(amplitude_window(rate));
    let peak = buffer[start..].iter().fold(0.0f32, |max, &s| {
        let abs = s.abs();
        if abs.is_finite() {
            max.max(abs)
        } else {
            max
        }
    });
    peak.clamp(0.0, 1.0)
}

/// Push externally-captured system-audio samples on platforms where cpal
/// cannot open a loopback device (macOS, Linux). Samples are forwarded via
/// the audio worker channel so they land in both audio_buffer_secondary
/// (meeting worker) and aec_ref_ring (AEC3 far-end reference) — identical
/// to what the Windows WASAPI loopback callback does.
///
/// Sample rate (Hz) of the currently active cpal mic stream. Returns
/// 0 when no recording is in flight. Used by the macOS
/// `SystemAudioCaptureService` (ScreenCaptureKit loopback) so it can
/// configure SCStream at the SAME rate the mic is running at —
/// hardcoding 48 kHz when the mic is at 16 kHz (BT A2DP) forces
/// the macOS audio HAL to renegotiate the global mixer, which
/// degrades headphone output during meetings.
#[no_mangle]
pub extern "C" fn dimmy_get_active_mic_sample_rate() -> c_int {
    crate::audio::active_mic_sample_rate() as c_int
}

/// Device-native sample rate of the live cpal mic (Hz), or 0 when no
/// recording is in flight. Distinct from
/// `dimmy_get_active_mic_sample_rate` which returns the canonical
/// post-resample rate (48 kHz). macOS SystemAudioCaptureService uses
/// this to size SCStream at the actual wire rate (e.g. 16 kHz on
/// BT-HFP), so SCKit doesn't deliver upsampled garbage tagged 48 kHz.
#[no_mangle]
pub extern "C" fn dimmy_get_active_mic_device_rate() -> c_int {
    crate::audio::active_mic_device_rate() as c_int
}

/// Probe the sample rate cpal WOULD open the configured mic at,
/// without actually opening a stream. Reads `default_input_config()`
/// on the user-selected device (or system default if none picked).
///
/// Useful for callers that need to know the rate BEFORE cpal has
/// activated the stream — e.g. macOS `SystemAudioCaptureService`
/// closes the race where `dimmy_get_active_mic_sample_rate` returns
/// 0 because the cpal Start command (sent by `dimmy_meeting_start`)
/// hasn't been serviced yet when SCStream starts. With this probe
/// the SCStream rate always matches what cpal will use, so the
/// secondary samples land in the audio_buffer_secondary at the same
/// rate as the audio.wav / audio_system.wav header.
///
/// Returns the probed rate (Hz), or 0 if no device is available.
#[no_mangle]
pub extern "C" fn dimmy_probe_primary_sample_rate() -> c_int {
    let st = state();
    let selected = st.selected_device.lock().ok().and_then(|d| d.clone());
    crate::audio::primary_sample_rate(&selected, &crate::audio::AudioSource::Mic) as c_int
}

/// `samples`     — interleaved f32 PCM, [-1.0, 1.0] expected (clamped).
/// `count`       — number of f32 values.
/// `sample_rate` — native rate of the SCStream / loopback source. When
///                 `> 0` it ALSO updates the loopback rate the meeting
///                 worker uses to size `audio_system.wav`'s WAV header
///                 (via `crate::audio::secondary_sample_rate`). The
///                 first non-zero push during a meeting is therefore
///                 enough to keep header and samples in sync — but
///                 prefer pre-setting via `dimmy_set_loopback_sample_rate`
///                 so the WAV is opened at the right rate from the
///                 first byte. `sample_rate <= 0` is treated as "no
///                 information"; the prior override (or platform
///                 fallback) stays in effect.
///
/// Returns 0 on success, -1 on null / bad args / channel send failure.
///
/// # Safety
///
/// `samples` must be a valid pointer to at least `count` f32 values.
#[no_mangle]
pub unsafe extern "C" fn dimmy_push_loopback_audio(
    samples: *const c_float,
    count: c_int,
    sample_rate: c_int,
) -> c_int {
    if samples.is_null() || count <= 0 {
        return -1;
    }
    #[cfg(feature = "sim-audio")]
    if crate::sim_audio::system_active() {
        return 0;
    }
    if sample_rate > 0 {
        let rate = sample_rate as u32;
        if (8_000..=192_000).contains(&rate) {
            crate::audio::set_loopback_sample_rate_override(rate);
        }
    }
    let slice = std::slice::from_raw_parts(samples, count as usize);
    let vec: Vec<f32> = slice.iter().map(|&s| s.clamp(-1.0, 1.0)).collect();
    // Pass the validated source rate down to the worker so it can rebuild
    // its LinearResampler iff the rate changed (BT renegotiation / output
    // device swap mid-meeting). 0 means "no info" — the worker reads the
    // override stashed by set_loopback_sample_rate as a fallback.
    let src_rate_for_worker: u32 = if sample_rate > 0 {
        let r = sample_rate as u32;
        if (8_000..=192_000).contains(&r) {
            r
        } else {
            0
        }
    } else {
        0
    };
    let st = state();
    match st.audio_tx.lock() {
        Ok(tx) => match tx.send(crate::audio::AudioCommand::PushLoopback(
            vec,
            src_rate_for_worker,
        )) {
            Ok(_) => 0,
            Err(_) => -1,
        },
        Err(_) => -1,
    }
}

/// Tell the Rust core the sample rate at which the next
/// `dimmy_push_loopback_audio` stream will deliver samples. Called by
/// the macOS `SystemAudioCaptureService` BEFORE `dimmy_meeting_start`
/// so the meeting worker opens `audio_system.wav` with the correct
/// header (otherwise the WAV is sized at the legacy 48 kHz fallback
/// while SCStream pushes at the cpal mic rate, e.g. 16 kHz on BT-HFP,
/// and playback / STT are 3× off).
///
/// `rate == 0` clears the override (next read falls back to the
/// platform default). Out-of-range values (outside 8 kHz..=192 kHz)
/// are ignored — caller-side input range error, not worth aborting.
///
/// Returns 0 on success, -1 on out-of-range input (override not
/// changed).
#[no_mangle]
pub extern "C" fn dimmy_set_loopback_sample_rate(rate: c_int) -> c_int {
    if rate < 0 {
        return -1;
    }
    let r = rate as u32;
    if r != 0 && !(8_000..=192_000).contains(&r) {
        return -1;
    }
    crate::audio::set_loopback_sample_rate_override(r);
    0
}

/// Get device list as JSON array. Caller must NOT free the returned pointer.
/// The string is valid until the next call to this function.
#[no_mangle]
pub extern "C" fn dimmy_list_devices_json(out_buf: *mut c_char, buf_len: c_int) -> c_int {
    let devices = crate::audio::list_input_devices();
    let json = serde_json::to_string(&devices).unwrap_or_else(|_| "[]".to_string());
    write_to_buf(&json, out_buf, buf_len)
}

/// Check audio device health. Returns JSON with diagnostic info.
/// Fields: has_devices (bool), device_count (int), selected_available (bool),
/// default_device (string|null), selected_device (string|null),
/// can_open_stream (bool), error (string|null)
#[no_mangle]
pub extern "C" fn dimmy_check_audio_health(out_buf: *mut c_char, buf_len: c_int) -> c_int {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

    let host = cpal::default_host();
    let devices = crate::audio::list_input_devices();
    let device_count = devices.len();
    let has_devices = device_count > 0;

    let default_device = host.default_input_device();
    let default_name = default_device
        .as_ref()
        .and_then(|d| d.name().ok())
        .unwrap_or_default();

    // Check if selected device exists
    let selected = GLOBAL_STATE
        .get()
        .and_then(|st| st.selected_device.lock().ok().and_then(|d| d.clone()));
    let selected_available = match &selected {
        Some(name) => devices.iter().any(|d| d == name),
        None => has_devices, // no selection = will use default
    };

    // Try to actually open a stream on the target device (quick probe)
    let mut can_open = false;
    let mut error: Option<String> = None;

    let probe_device = if let Some(ref name) = selected {
        host.input_devices()
            .ok()
            .and_then(|mut devs| devs.find(|d| d.name().ok().as_deref() == Some(name.as_str())))
            .or(default_device)
    } else {
        default_device
    };

    if let Some(dev) = probe_device {
        match dev.default_input_config() {
            Ok(config) => {
                if crate::audio::is_hands_free_shape(config.channels(), config.sample_rate().0) {
                    // A Bluetooth headset mic. Opening a capture stream here,
                    // even for the millisecond this probe needs, drags the
                    // headset off A2DP into hands-free and straight back - and
                    // the user hears that round trip as their music stuttering
                    // the moment Dimmy launches, or dropping out entirely.
                    // The device enumerating and reporting a config is proof
                    // enough that it is there; a genuinely unusable mic still
                    // surfaces on the first real recording, which has its own
                    // error path. Reported 2026-08-24.
                    crate::log(
                        "[AudioHealth] hands-free (Bluetooth) mic - skipping the open probe",
                    );
                    can_open = true;
                } else {
                    // Try building a stream briefly to verify device access
                    let result = dev.build_input_stream(
                        &config.into(),
                        |_data: &[f32], _: &cpal::InputCallbackInfo| {},
                        |err| {
                            let _ = err;
                        },
                        None,
                    );
                    match result {
                        Ok(stream) => match stream.play() {
                            Ok(()) => {
                                can_open = true;
                                // Drop stream immediately - we just needed to verify
                                drop(stream);
                            }
                            Err(e) => error = Some(format!("Stream play failed: {}", e)),
                        },
                        Err(e) => error = Some(format!("Cannot open audio stream: {}", e)),
                    }
                }
            }
            Err(e) => error = Some(format!("Cannot get device config: {}", e)),
        }
    } else {
        error = Some("No audio input device found".to_string());
    }

    let selected_json = match &selected {
        Some(s) => format!("\"{}\"", s.replace('"', "\\\"")),
        None => "null".to_string(),
    };
    let error_json = match &error {
        Some(e) => format!("\"{}\"", e.replace('"', "\\\"")),
        None => "null".to_string(),
    };

    let json = format!(
        r#"{{"has_devices":{},"device_count":{},"selected_available":{},"default_device":"{}","selected_device":{},"can_open_stream":{},"error":{}}}"#,
        has_devices,
        device_count,
        selected_available,
        default_name.replace('"', "\\\""),
        selected_json,
        can_open,
        error_json
    );

    // Postcondition: JSON must be valid
    assert!(
        serde_json::from_str::<serde_json::Value>(&json).is_ok(),
        "dimmy_check_audio_health: produced invalid JSON: {}",
        json
    );

    log(&format!("[AudioHealth] {}", json));
    write_to_buf(&json, out_buf, buf_len)
}

// ── LLM ─────────────────────────────────────────────────────────────

/// Cycle LLM style. direction: +1 = next, -1 = previous.
/// Invalid direction is silently ignored (logged).
#[no_mangle]
pub extern "C" fn dimmy_cycle_llm_style(direction: c_int) {
    if direction != 1 && direction != -1 {
        log(&format!(
            "ERROR: dimmy_cycle_llm_style called with invalid direction: {}",
            direction
        ));
        return;
    }
    let st = state();
    if let Ok(mut style) = st.llm_style.lock() {
        let styles = crate::llm::LlmStyle::ALL;
        let idx = styles.iter().position(|s| *s == *style).unwrap_or(0);
        let new_idx = if direction > 0 {
            (idx + 1) % styles.len()
        } else {
            (idx + styles.len() - 1) % styles.len()
        };
        *style = styles[new_idx];

        // Update llm_enabled based on style
        if let Ok(mut enabled) = st.llm_enabled.lock() {
            *enabled = styles[new_idx] != crate::llm::LlmStyle::Off;
        }

        emit_event(
            "style_changed",
            &format!(r#"{{"style":"{}"}}"#, styles[new_idx].as_str()),
        );
    }
}

/// Cycle LLM tone. direction: +1 = next, -1 = previous.
/// Invalid direction is silently ignored (logged).
#[no_mangle]
pub extern "C" fn dimmy_cycle_llm_tone(direction: c_int) {
    if direction != 1 && direction != -1 {
        log(&format!(
            "ERROR: dimmy_cycle_llm_tone called with invalid direction: {}",
            direction
        ));
        return;
    }
    let st = state();
    if let Ok(mut tone) = st.llm_tone.lock() {
        let tones = crate::llm::LlmTone::ALL;
        let idx = tones.iter().position(|t| *t == *tone).unwrap_or(0);
        let new_idx = if direction > 0 {
            (idx + 1) % tones.len()
        } else {
            (idx + tones.len() - 1) % tones.len()
        };
        *tone = tones[new_idx];

        emit_event(
            "tone_changed",
            &format!(r#"{{"tone":"{}"}}"#, tones[new_idx].as_str()),
        );
    }
}

/// Process text through LLM enhancement. Reads style/tone/config from global state.
/// Returns length written to buffer, or -1 on error, 0 if LLM disabled/style=Off.
///
/// # Safety
/// `text_ptr` must be a valid null-terminated UTF-8 C string.
/// `out_buf` must point to a buffer of at least `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_process_with_llm(
    text_ptr: *const c_char,
    out_buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    // Preconditions
    if text_ptr.is_null() {
        log("ERROR: dimmy_process_with_llm called with null text_ptr");
        return -1;
    }
    if out_buf.is_null() || buf_len <= 0 {
        log("ERROR: dimmy_process_with_llm called with null/invalid buffer");
        return -1;
    }

    let text = match CStr::from_ptr(text_ptr).to_str() {
        Ok(s) => s,
        Err(_) => {
            log("ERROR: dimmy_process_with_llm: invalid UTF-8 in text_ptr");
            return -1;
        }
    };

    // Empty text → return empty (not an error)
    if text.is_empty() {
        return write_to_buf("", out_buf, buf_len);
    }

    let st = state();

    let global_enabled = st.llm_enabled.lock().map(|e| *e).unwrap_or(false);

    let mut style = st
        .llm_style
        .lock()
        .map(|s| *s)
        .unwrap_or(crate::llm::LlmStyle::Off);

    let tone = st
        .llm_tone
        .lock()
        .map(|t| *t)
        .unwrap_or(crate::llm::LlmTone::None);
    let custom_prompt = st
        .llm_custom_prompt
        .lock()
        .map(|p| p.clone())
        .unwrap_or_default();
    let mut translate_to = st
        .llm_translate_to
        .lock()
        .map(|t| t.clone())
        .unwrap_or_default();

    // Apply app-rule overrides if the foreground app captured at hotkey-
    // down matches one of the user's configured rules. First-match wins.
    // An empty override leaves style/translate as the user's defaults.
    //
    // Important: rule resolution runs BEFORE the global llm_enabled gate
    // so a per-app rule can FORCE enhance for a specific app even when
    // the user has the global LLM toggle off (their default mode is
    // "no enhancement", but Notepad++ specifically gets Acronyms style).
    let mut rule_forced_enhance = false;
    {
        let rules = st.app_rules.lock().map(|r| r.clone()).unwrap_or_default();
        let ctx = st
            .current_app_context
            .lock()
            .map(|c| c.clone())
            .unwrap_or_default();
        let ovr = crate::app_rules::resolve(&rules, &ctx);
        // Always log the resolution attempt so debugging "why didn't
        // my rule fire" requires only reading dimmy.log. We intentionally
        // log the rule count + the captured context so an empty rules
        // list is distinguishable from a no-match.
        log(&format!(
            "[AppRules] resolve ctx(process='{}', bundle='{}', wm='{}') against {} rule(s) → matched_idx={:?}",
            ctx.process_name,
            ctx.bundle_id,
            ctx.wm_class,
            rules.len(),
            ovr.matched_rule_index
        ));
        if let Some(s) = ovr.llm_style.as_deref() {
            let new_style = crate::llm::LlmStyle::from_str_lossy(s);
            log(&format!(
                "[AppRules] match #{} ctx={:?} style {:?} → {:?}",
                ovr.matched_rule_index.unwrap_or(usize::MAX),
                ctx.process_name,
                style,
                new_style
            ));
            style = new_style;
            // Rule fired with a non-off style → enhance even if the
            // global llm_enabled is false. The per-app rule is a
            // user-explicit override.
            if new_style != crate::llm::LlmStyle::Off {
                rule_forced_enhance = true;
            }
        }
        if let Some(t) = ovr.llm_translate_to {
            log(&format!(
                "[AppRules] match #{} translate_to '{}' → '{}'",
                ovr.matched_rule_index.unwrap_or(usize::MAX),
                translate_to,
                t
            ));
            translate_to = t;
        }
    }

    // Final gate: enhance / translate only when SOMETHING wants the
    // LLM to run. Three triggers can keep us alive past the gate:
    //   1. Global LLM toggle on (user's default mode is "enhance").
    //   2. An app rule fired with a non-off style for this app.
    //   3. The user picked a translate-target (pill scroll-wheel or
    //      pill menu → "Translate to: ..." — sets llm_translate_to
    //      independently of style).
    // The translate trigger was previously missing, so the dictation
    // flow swallowed the LLM call when style=Off even with a
    // translate target set — user-reported regression 2026-05-20.
    let translate_active = !translate_to.is_empty();
    if !global_enabled && !rule_forced_enhance && !translate_active {
        log("[LLM] global disabled, no rule, no translate target — pass-through");
        return write_to_buf(text, out_buf, buf_len);
    }
    if style == crate::llm::LlmStyle::Off && !translate_active {
        log("[LLM] style=off and no translate target — pass-through");
        return write_to_buf(text, out_buf, buf_len);
    }

    // ── Local LLM mode: bypass cloud entirely ─────────────────────
    let llm_mode = st
        .llm_mode
        .lock()
        .map(|m| m.clone())
        .unwrap_or_else(|_| "cloud".to_string());

    if llm_mode == "local" {
        let local_model_filename = st
            .local_llm_model
            .lock()
            .map(|m| m.clone())
            .unwrap_or_else(|_| crate::local_llm::DEFAULT_LLM_MODEL.to_string());
        let model_path = crate::local_llm::model_path(&local_model_filename);

        emit_event("status", r#"{"state":"processing"}"#);

        // The configured dictation language, so the instruction can NAME it —
        // the difference between 54 wrong-language answers in 192 and 1
        // (see build_local_system_prompt). Empty under auto-detect, where the
        // builder falls back to a weaker anchor rather than to nothing.
        let dict_lang = st.language.lock().map(|l| l.clone()).unwrap_or_default();

        match crate::local_llm::process_text_local(
            &model_path,
            text,
            style,
            tone,
            &custom_prompt,
            &translate_to,
            &dict_lang,
        ) {
            Ok(enhanced) => {
                let preview = if enhanced.len() > 120 {
                    format!("{}...", crate::truncate_utf8(&enhanced, 120))
                } else {
                    enhanced.clone()
                };
                log(&format!(
                    "Local LLM complete: {} chars → {} chars: {:?}",
                    text.len(),
                    enhanced.len(),
                    preview
                ));
                return write_to_buf(&enhanced, out_buf, buf_len);
            }
            Err(e) => {
                let err_msg = format!("{}", e);
                log(&format!("ERROR: Local LLM failed: {}", err_msg));
                // Structured, so the host raises a toast. A message-only
                // `error` flashes the pill for two seconds and vanishes —
                // exactly how four Groq 403s went unexplained in July and the
                // 413s in August. Both cloud legs were given a `source` after
                // those; the LOCAL leg was not, and on 2026-09-05 it repeated
                // the same silence a third time: the user watched the LLM do
                // nothing, saw a red flash, and had no way to learn it was the
                // GPU running out of room.
                //
                // "out_of_memory" is the category worth separating: it is the
                // one the user can act on, by picking a smaller model.
                let category = if err_msg.contains("context creation failed")
                    || err_msg.to_lowercase().contains("allocate")
                {
                    "out_of_memory"
                } else if err_msg.contains("not found") {
                    "model_missing"
                } else {
                    "local_model"
                };
                emit_event(
                    "error",
                    &error_event_payload(
                        "llm",
                        &format!("Local LLM: {err_msg}"),
                        "local",
                        category,
                    ),
                );
                return write_to_buf(text, out_buf, buf_len); // graceful degradation
            }
        }
    }

    // ── Cloud LLM mode ──────────────────────────────────────────
    let llm_url = st.llm_api_url.lock().map(|u| u.clone()).unwrap_or_default();
    let llm_model = st
        .llm_api_model
        .lock()
        .map(|m| m.clone())
        .unwrap_or_default();
    let auth_method = st
        .llm_auth_method
        .lock()
        .map(|s| s.clone())
        .unwrap_or_else(|_| "api_key".to_string());

    // Subscription mode bypasses the API-key check — the local `claude`
    // CLI carries auth via the user's saved Anthropic OAuth token in
    // ~/.claude/credentials.json. The legacy `claude-code://` URL is
    // also a "no API key" signal, kept for back-compat with configs
    // from the first iteration.
    let is_subscription = auth_method == "subscription"
        || crate::claude_code::is_claude_code_url(&llm_url)
        || crate::codex::is_codex_url(&llm_url);

    // Resolve the dispatch API key. The LLM vendor is derived from `llm_url`, so
    // we only ever read THAT vendor's scopes — never a different provider's. Read
    // the LLM scope first, then fall back to the SAME vendor's STT-scope key: the
    // unified Providers card stores one key per provider across every scope, and a
    // key entered anywhere for the vendor must work for the LLM too. (The old
    // `llm_use_same_key=false` branch read ONLY the LLM scope, so a Gemini key
    // saved in the STT scope gave a spurious "no API key configured" while the
    // Providers card showed "Connected".)
    let api_key = if is_subscription {
        String::new()
    } else {
        let llm_vendor = Provider::from_url(&llm_url);
        let use_kr = st.use_keyring.lock().map(|k| *k).unwrap_or(false);
        let llm_scope =
            crate::load_key_with_store(&st.key_store, KeyringScope::Llm(llm_vendor), use_kr)
                .unwrap_or_default();
        let raw = if !llm_scope.is_empty() {
            llm_scope
        } else {
            crate::load_key_with_store(&st.key_store, KeyringScope::Stt(llm_vendor), use_kr)
                .unwrap_or_default()
        };
        if raw.is_empty() {
            log("ERROR: dimmy_process_with_llm: no LLM API key available");
            emit_event("error", r#"{"message":"No LLM API key configured"}"#);
            // Return original text on key error (graceful degradation)
            return write_to_buf(text, out_buf, buf_len);
        }
        raw
    };

    // Resolve URL: use LLM-specific URL or default
    let api_url = if !llm_url.is_empty() {
        llm_url
    } else {
        crate::DEFAULT_LLM_URL.to_string()
    };

    let api_model = if !llm_model.is_empty() {
        llm_model
    } else {
        crate::DEFAULT_LLM_MODEL.to_string()
    };

    emit_event("status", r#"{"state":"processing"}"#);

    let rt = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(e) => {
            log(&format!(
                "ERROR: dimmy_process_with_llm: failed to create runtime: {}",
                e
            ));
            return write_to_buf(text, out_buf, buf_len);
        }
    };

    let llm_start = std::time::Instant::now();
    let result = rt.block_on(crate::llm::process_text(
        &api_url,
        &api_model,
        &api_key,
        text,
        style,
        tone,
        &custom_prompt,
        &translate_to,
        &auth_method,
    ));
    let llm_processing_ms = llm_start.elapsed().as_millis() as u64;
    let llm_provider_static: &'static str = crate::telemetry::sanitize::provider_from_url(&api_url);

    match result {
        Ok(enhanced) => {
            log(&format!(
                "LLM processing complete: {} chars → {} chars",
                text.len(),
                enhanced.len()
            ));
            crate::telemetry::track(crate::telemetry::Event::LlmApplied {
                mode: "cloud",
                provider: llm_provider_static,
                style: style.as_str().to_string(),
                tone: tone.as_str().to_string(),
                processing_ms: llm_processing_ms,
                success: true,
            });
            write_to_buf(&enhanced, out_buf, buf_len)
        }
        Err(e) => {
            let err_msg = format!("{}", e);
            log(&format!("ERROR: LLM processing failed: {}", err_msg));
            let category =
                crate::telemetry::sanitize::error_category(&err_msg, llm_http_status(&e));
            crate::telemetry::track(crate::telemetry::Event::LlmFailed {
                mode: "cloud",
                provider: llm_provider_static,
                error_category: category,
            });
            crate::telemetry::report(
                crate::telemetry::Subsystem::Llm,
                llm_report_kind(&e, category),
                llm_provider_static,
                &err_msg,
            );
            // `source` is what promotes this from a pill flash to a toast
            // the user can actually read. See `error_event_payload`.
            emit_event(
                "error",
                &error_event_payload("llm", &err_msg, llm_provider_static, category),
            );
            // Return original text on LLM failure (graceful degradation)
            write_to_buf(text, out_buf, buf_len)
        }
    }
}

/// Command Mode: transform (or replace) the user's currently-selected
/// text using their spoken instruction. The host captures the selection
/// at hotkey-press and the transcript after STT, then calls this with
/// both. The selection is OPTIONAL: with one we build a transform/replace
/// prompt (`llm::build_command_transform_prompt`); without one we build a
/// generate-and-insert prompt (`llm::build_command_generate_prompt`) so the
/// spoken words become content inserted at the cursor. Either way the model
/// decides the sub-case in one call — no host-side heuristic, no extra
/// round-trip. Dispatches through the DICTATION LLM config (fast path),
/// NOT the recap config: command mode is a dictation-adjacent action.
///
/// Return-code contract:
/// ```text
/// >0  bytes written to out_buf (success)
/// -1  invalid input (null ptr, bad UTF-8, empty spoken — selection may be empty)
/// -2  LLM dispatch failed (network / API error)
/// -3  no LLM API key configured (cloud, non-subscription)
/// -4  local mode but the model file is not on disk
/// -5  failed to create the async runtime
/// ```
///
/// # Safety
/// `selection_ptr` and `spoken_ptr` must be valid NUL-terminated C
/// strings; `out_buf` must point to at least `buf_len` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_command_transform(
    selection_ptr: *const c_char,
    spoken_ptr: *const c_char,
    out_buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if selection_ptr.is_null() || spoken_ptr.is_null() || out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    // Streamed text from here is command output, never a recap.
    let _purpose = crate::llm::StreamPurpose::Command.mark();
    // Selection is OPTIONAL. With a selection → transform/replace it. Without
    // one → the spoken words are a generation instruction whose result gets
    // inserted at the cursor. Empty/whitespace selection collapses to None.
    let selection = match CStr::from_ptr(selection_ptr).to_str() {
        Ok(s) if !s.trim().is_empty() => Some(s.to_string()),
        Ok(_) => None,
        Err(_) => return -1,
    };
    let spoken = match CStr::from_ptr(spoken_ptr).to_str() {
        Ok(s) if !s.trim().is_empty() => s.to_string(),
        _ => return -1,
    };

    let prompt = match selection {
        Some(ref sel) => crate::llm::build_command_transform_prompt(sel, &spoken),
        None => crate::llm::build_command_generate_prompt(&spoken),
    };

    let st = state();
    emit_event("status", r#"{"state":"processing"}"#);

    // ── Local LLM mode ───────────────────────────────────────────
    let llm_mode = st
        .llm_mode
        .lock()
        .map(|m| m.clone())
        .unwrap_or_else(|_| "cloud".to_string());

    if llm_mode == "local" {
        let model_filename = st
            .local_llm_model
            .lock()
            .map(|m| m.clone())
            .unwrap_or_else(|_| crate::local_llm::DEFAULT_LLM_MODEL.to_string());
        let model_path = crate::local_llm::model_path(&model_filename);
        if !model_path.is_file() {
            log(&format!(
                "[CmdMode] local mode but model not on disk: {}",
                model_path.display()
            ));
            return -4;
        }
        return match crate::local_llm::process_raw_prompt_local(&model_path, &prompt, 4096) {
            Ok(text) => write_to_buf(text.trim(), out_buf, buf_len),
            Err(e) => {
                log(&format!("[CmdMode] local transform failed: {}", e));
                crate::telemetry::report(
                    crate::telemetry::Subsystem::Command,
                    "local_failed",
                    "local",
                    &e.to_string(),
                );
                -2
            }
        };
    }

    // ── Cloud / subscription mode ────────────────────────────────
    // Resolve the dictation LLM dispatch (mirrors dimmy_process_with_llm's
    // cloud branch but without the style/tone/app-rule machinery — command
    // mode carries its own instruction in the prompt). Subscription
    // bypasses the key check via the local `claude` CLI.
    let llm_url = st.llm_api_url.lock().map(|u| u.clone()).unwrap_or_default();
    let llm_model = st
        .llm_api_model
        .lock()
        .map(|m| m.clone())
        .unwrap_or_default();
    let auth_method = st
        .llm_auth_method
        .lock()
        .map(|s| s.clone())
        .unwrap_or_else(|_| "api_key".to_string());
    let is_subscription = auth_method == "subscription"
        || crate::claude_code::is_claude_code_url(&llm_url)
        || crate::codex::is_codex_url(&llm_url);

    let api_key = if is_subscription {
        String::new()
    } else {
        let llm_vendor = Provider::from_url(&llm_url);
        let use_kr = st.use_keyring.lock().map(|k| *k).unwrap_or(false);
        // LLM scope first, then the SAME vendor's STT scope (one key per provider
        // — see dimmy_process_with_llm). Fixes a spurious -3 when the vendor's key
        // lives only in the STT scope while the Providers card shows "Connected".
        let llm_scope =
            crate::load_key_with_store(&st.key_store, KeyringScope::Llm(llm_vendor), use_kr)
                .unwrap_or_default();
        let raw = if !llm_scope.is_empty() {
            llm_scope
        } else {
            crate::load_key_with_store(&st.key_store, KeyringScope::Stt(llm_vendor), use_kr)
                .unwrap_or_default()
        };
        if raw.is_empty() {
            log("[CmdMode] no LLM API key configured");
            emit_event("error", r#"{"message":"No LLM API key configured"}"#);
            return -3;
        }
        raw
    };

    let api_url = if !llm_url.is_empty() {
        llm_url
    } else {
        crate::DEFAULT_LLM_URL.to_string()
    };
    let api_model = if !llm_model.is_empty() {
        llm_model
    } else {
        crate::DEFAULT_LLM_MODEL.to_string()
    };

    let rt = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(e) => {
            log(&format!("[CmdMode] runtime create failed: {}", e));
            crate::telemetry::report(
                crate::telemetry::Subsystem::Command,
                "runtime_build_failed",
                "",
                "",
            );
            return -5;
        }
    };
    let result = rt.block_on(crate::llm::process_raw_prompt(
        &api_url,
        &api_model,
        &api_key,
        &prompt,
        4096,
        &auth_method,
    ));
    match result {
        Ok(text) => write_to_buf(text.trim(), out_buf, buf_len),
        Err(e) => {
            let err_msg = format!("{}", e);
            log(&format!("[CmdMode] cloud transform failed: {}", err_msg));
            crate::telemetry::report(
                crate::telemetry::Subsystem::Command,
                llm_report_kind(
                    &e,
                    crate::telemetry::sanitize::error_category(&err_msg, llm_http_status(&e)),
                ),
                crate::telemetry::sanitize::provider_from_url(&api_url),
                &err_msg,
            );
            emit_event(
                "error",
                &format!(
                    r#"{{"message":"Command: {}"}}"#,
                    err_msg.replace('"', "\\\"")
                ),
            );
            -2
        }
    }
}

// ── Stats ───────────────────────────────────────────────────────────

/// Update cumulative stats. Returns 0=OK, -1=invalid input.
#[no_mangle]
pub extern "C" fn dimmy_update_stats(words: c_int, speaking_secs: f64) -> c_int {
    // Preconditions: stats must be non-negative and finite
    if words < 0 {
        log(&format!(
            "ERROR: dimmy_update_stats called with negative words: {}",
            words
        ));
        return -1;
    }
    if speaking_secs < 0.0 || !speaking_secs.is_finite() {
        log(&format!(
            "ERROR: dimmy_update_stats called with invalid speaking_secs: {}",
            speaking_secs
        ));
        return -1;
    }

    let st = state();
    if let Ok(mut w) = st.stats_total_words.lock() {
        *w += words as u64;
    }
    if let Ok(mut s) = st.stats_total_speaking_secs.lock() {
        *s += speaking_secs;
    }
    // Persist
    if let Ok(cfg) = crate::snapshot_config(st) {
        save_config_file(&cfg);
    }
    0
}

// ── Utility ─────────────────────────────────────────────────────────

/// Check if an API key is configured. Returns 1=yes, 0=no.
#[no_mangle]
pub extern "C" fn dimmy_has_api_key() -> c_int {
    let st = state();
    st.api_key.lock().map(|k| k.is_some() as c_int).unwrap_or(0)
}

/// Return the version string from Cargo.toml into caller-provided buffer.
/// Returns number of bytes written, or -1 on error.
#[no_mangle]
pub extern "C" fn dimmy_get_version(out_buf: *mut c_char, buf_len: c_int) -> c_int {
    write_to_buf(crate::VERSION, out_buf, buf_len)
}

// ── Meeting mode ─────────────────────────────────────────────────

/// Start a long-form meeting session. Spins up a fresh audio capture
/// (independent of the dictation hotkey path) and a MeetingSession
/// worker that streams the recorded WAV to disk and transcribes
/// chunks every 15 s. Returns 0 on success and writes the meeting id
/// to `out_buf`. Returns -1 if a session is already active, -2 on
/// audio-capture start failure, -3 on filesystem error, -4 while a
/// dictation is recording (finish it first).
///
/// # Safety
/// `out_buf` must be a valid writable buffer of `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_meeting_start(out_buf: *mut c_char, buf_len: c_int) -> c_int {
    if out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    {
        let guard = match MEETING.lock() {
            Ok(g) => g,
            Err(_) => return -1,
        };
        if guard.is_some() {
            return -1; // already active
        }
    }

    let st = state();
    let selected_device = st.selected_device.lock().ok().and_then(|d| d.clone());
    // Always-mix (2026-05-08). The legacy `audio_source` config field
    // is honoured only for the rate-probe call below where some
    // backward-compat tests still set it explicitly. Capture itself
    // always opens both mic + loopback so the meeting worker has both
    // tracks regardless of what the user had configured pre-refactor.
    let mt_source = crate::audio::AudioSource::Mix;
    let _legacy_source_unused = st.audio_source.lock();
    // Meeting buffers always run at the canonical rate (48 kHz). The
    // cpal callbacks in audio.rs resample from the device-native rate
    // before pushing, so the WAV writer + STT both see a stable rate
    // regardless of the mic/loopback's actual hardware rate AND
    // regardless of any mid-meeting device swap (BT ↔ speakers ↔ USB
    // headset). Pre-resampling design (2026-05-19) used the mic's
    // native rate which broke when a device-swap mid-meeting changed
    // the effective rate without updating the WAV header — audio
    // played back "rallentato" because the writer thought it was
    // still at the original device rate.
    let device_sr = crate::audio::MEETING_CANONICAL_RATE;
    log(&format!(
        "[Meeting] canonical_rate={} source={:?}",
        device_sr, mt_source
    ));
    if let Ok(mut sr) = st.audio_sample_rate.lock() {
        *sr = device_sr;
    }
    // Claim the capture (crate::capture) before touching the buffers: a
    // previous worker still finishing must not act on what we are about to
    // put in them, and a running dictation must not lose its audio to us
    // (it used to: ending that dictation then killed the meeting's capture).
    let claim = match crate::capture::claim_meeting() {
        Ok(c) => c,
        Err(crate::capture::Busy::Dictation) => {
            log("[Meeting] start refused — a dictation is recording (rc=-4)");
            return -4;
        }
        Err(busy) => {
            log(&format!(
                "[Meeting] start refused — capture held by {busy:?}"
            ));
            return -1;
        }
    };
    // Any meeting still stopping in the background must not tear the shared
    // audio state down under us from here on.
    MEETING_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    // Clear any stale buffers from a previous recording so the meeting
    // worker starts at offset 0 on both primary and secondary streams.
    if let Ok(mut b) = st.audio_buffer.lock() {
        b.clear();
    }
    if let Ok(mut b) = st.audio_buffer_secondary.lock() {
        b.clear();
    }
    let _ = st.audio_tx.lock().map(|tx| {
        tx.send(crate::audio::AudioCommand::Start {
            device_name: selected_device,
            source: mt_source,
        })
    });

    // Snapshot the user's STT configuration so the meeting worker uses
    // the SAME backend (cloud or local) the dictation pipeline does.
    // Avoids the previous trap where meeting hardcoded a backend and
    // silently produced empty transcripts when the user's setup didn't
    // match (cloud user → meeting tried local; missing local model file
    // → meeting tried whisper anyway → "model not found" loop).
    let stt_snapshot = crate::meeting::SttSnapshot {
        mode: st
            .stt_mode
            .lock()
            .ok()
            .map(|s| s.clone())
            .unwrap_or_else(|| "local".to_string()),
        api_url: st
            .api_url
            .lock()
            .ok()
            .map(|s| s.clone())
            .unwrap_or_default(),
        api_model: st
            .api_model
            .lock()
            .ok()
            .map(|s| s.clone())
            .unwrap_or_default(),
        api_key: st.api_key.lock().ok().and_then(|k| k.clone()),
        // Compose user's free-form prompt + dict into one biasing
        // string so the meeting worker's STT path (cloud or local
        // Whisper) gets the same vocabulary advantage as live
        // dictation. user_dict isn't a field on SttSnapshot itself —
        // we squash it into `prompt` here at snapshot time.
        prompt: crate::compose_stt_prompt(
            &st.prompt.lock().ok().map(|s| s.clone()).unwrap_or_default(),
            &st.user_dict
                .lock()
                .ok()
                .map(|d| d.clone())
                .unwrap_or_default(),
        ),
        local_model: st
            .local_model
            .lock()
            .ok()
            .map(|s| s.clone())
            .unwrap_or_default(),
        // Through the SAME resolver dictation uses. Without it a meeting
        // whose chosen engine has no bundle on disk logged one error per
        // 30 s window and wrote an empty transcript for the whole hour --
        // silent precisely because a meeting, unlike a dictation, has no
        // moment where someone is waiting for words to appear.
        local_backend: effective_local_backend(
            &st.local_stt_backend
                .lock()
                .ok()
                .map(|s| s.clone())
                .unwrap_or_else(|| "whisper".to_string()),
        )
        .to_string(),
        language: st
            .language
            .lock()
            .ok()
            .map(|s| s.clone())
            .unwrap_or_else(|| "auto".to_string()),
        chunk_secs: st.meeting_chunk_secs.lock().ok().map(|s| *s),
        preprocessing_enabled: st.preprocessing_enabled.lock().map(|b| *b).unwrap_or(true),
        // Nemotron diarizes with its own GGUF model, inside the stream; the
        // other engines label through diarize.rs's ONNX one.
        speaker_labels: st.diarization_enabled.lock().map(|b| *b).unwrap_or(false)
            && (crate::diarize::model_present()
                || (st
                    .local_stt_backend
                    .lock()
                    .is_ok_and(|b| b.as_str() == "nemotron")
                    && crate::nemotron::diarizer_present())),
    };
    // Both buffers always run at the canonical 48 kHz (see device_sr
    // comment above) — secondary cpal callback resamples too.
    let system_sr = crate::audio::MEETING_CANONICAL_RATE;
    log(&format!(
        "[Meeting] mic_sr={} system_sr={} source={:?}",
        device_sr, system_sr, mt_source
    ));
    let session = match crate::meeting::MeetingSession::start_claimed(
        claim,
        st.audio_buffer.clone(),
        st.audio_buffer_secondary.clone(),
        device_sr,
        system_sr,
        mt_source,
        stt_snapshot,
    ) {
        Ok(s) => s,
        Err(e) => {
            crate::capture::meeting_released(claim, &[]);
            log(&format!("[Meeting] start failed: {}", e));
            crate::telemetry::report(
                crate::telemetry::Subsystem::Meeting,
                "start_failed",
                "",
                &e.to_string(),
            );
            // Best-effort: stop the audio we just started so the next
            // Start doesn't error on "already running".
            let _ = st
                .audio_tx
                .lock()
                .map(|tx| tx.send(crate::audio::AudioCommand::Stop));
            return -3;
        }
    };
    let id = session.id().to_string();
    if let Ok(mut g) = MEETING.lock() {
        *g = Some(session);
    }
    log(&format!("[Meeting] active id={}", id));
    emit_meeting_state_event(true, false);
    write_to_buf(&id, out_buf, buf_len)
}

/// Stop the active meeting and return a JSON bundle with the id, dir,
/// transcript, duration, chunk_count, error. Caller is then expected
/// to optionally run dimmy_process_with_llm on the transcript and
/// call dimmy_meeting_save_post_process to persist the recap +
/// actions. Returns the byte length of the JSON, or -1 if no
/// meeting is active.
///
/// # Safety
/// `out_buf` must be a valid writable buffer of `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_meeting_stop(out_buf: *mut c_char, buf_len: c_int) -> c_int {
    if out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    let session = {
        let mut guard = match MEETING.lock() {
            Ok(g) => g,
            Err(_) => return -1,
        };
        match guard.take() {
            Some(s) => s,
            None => return -1,
        }
    };
    let claim = session.claim();
    crate::capture::meeting_stopping(claim);
    // Notify subscribers BEFORE the (potentially seconds-long) drain
    // happens — the pill should leave the meeting-active visual the
    // instant the user clicked Stop, not after the worker finishes
    // its last STT chunk.
    emit_meeting_state_event(false, false);
    // Re-arm the call-detector stop-suggestion path so a NEXT meeting
    // started from another detection isn't sitting on stale flags.
    {
        let now = now_epoch_secs();
        let mut g = call_detector_lock();
        g.meeting_stopped_at(now);
    }

    // The generation this stop belongs to. A meeting started while we drain
    // takes ownership of the shared audio state, and everything below that
    // touches it is then skipped — see `stop_owns_shared_audio`.
    let my_generation = MEETING_GENERATION.load(std::sync::atomic::Ordering::SeqCst);
    let still_ours = || {
        stop_owns_shared_audio(
            my_generation,
            MEETING_GENERATION.load(std::sync::atomic::Ordering::SeqCst),
        )
    };

    // Stop audio capture in parallel with the worker drain — the
    // worker's stop() blocks for up to one chunk's transcribe time
    // (a few hundred ms), so we issue the cpal Stop first.
    let st = state();
    if still_ours() {
        let _ = st
            .audio_tx
            .lock()
            .map(|tx| tx.send(crate::audio::AudioCommand::Stop));
        if let Ok(mut r) = st.recording.lock() {
            *r = false;
        }
    }

    let result = session.stop();
    crate::coreml_encoder::run_deferred();
    // The worker hands the buffers back (and frees them) as soon as its
    // audio is on disk. This only covers a worker that never got there
    // (panicked or abandoned): released here, still only if nothing else
    // claimed the capture meanwhile. The old unconditional clear at this
    // point wiped a dictation started during "Wrapping up" (2026-11-09).
    if crate::capture::meeting_released(claim, &[&st.audio_buffer, &st.audio_buffer_secondary]) {
        log("[Meeting] capture released at stop (the worker did not get to it)");
    } else if !still_ours() {
        log("[Meeting] stop finished after the NEXT meeting started — leaving the shared audio state to it");
    }
    let backend = state()
        .local_stt_backend
        .lock()
        .map(|b| b.clone())
        .unwrap_or_default();
    let json = serde_json::json!({
        "id": result.id,
        "dir": result.dir.to_string_lossy(),
        "transcript": result.transcript,
        "duration_secs": result.duration_secs,
        "chunk_count": result.chunk_count,
        "error": result.error,
        "speakers_labeled": result.speakers_labeled,
        "speaker_pass": crate::meeting::speaker_pass_after_stop(
            result.speakers_labeled,
            effective_local_backend(&backend),
            result.duration_secs,
        ),
    })
    .to_string();
    write_to_buf(&json, out_buf, buf_len)
}

/// Persist the post-process LLM artefacts (recap, actions JSON,
/// optional translation) into the meeting directory. Each pointer
/// can be null/empty — empty fields are skipped, not written as
/// blank files. Returns 0 on success, -1 on any error.
///
/// `model_ptr` names the model that produced the recap; it is written
/// into the machine-readable AI-generated marker for provenance. Pass
/// null when the caller genuinely does not know (a wrong attribution is
/// worse than none) — the marker then omits the field, exactly as every
/// recap saved before this parameter existed does.
///
/// # Safety
/// All non-null `*const c_char` pointers must be valid null-
/// terminated UTF-8 C strings.
#[no_mangle]
pub unsafe extern "C" fn dimmy_meeting_save_post_process(
    dir_ptr: *const c_char,
    recap_ptr: *const c_char,
    actions_ptr: *const c_char,
    translated_ptr: *const c_char,
    model_ptr: *const c_char,
) -> c_int {
    if dir_ptr.is_null() {
        return -1;
    }
    let dir_str = match CStr::from_ptr(dir_ptr).to_str() {
        Ok(s) => s,
        Err(_) => return -1,
    };
    let dir = std::path::Path::new(dir_str);
    let recap = if recap_ptr.is_null() {
        ""
    } else {
        CStr::from_ptr(recap_ptr).to_str().unwrap_or("")
    };
    let actions = if actions_ptr.is_null() {
        ""
    } else {
        CStr::from_ptr(actions_ptr).to_str().unwrap_or("")
    };
    let translated = if translated_ptr.is_null() {
        None
    } else {
        match CStr::from_ptr(translated_ptr).to_str() {
            Ok(s) if !s.is_empty() => Some(s),
            _ => None,
        }
    };
    let model = if model_ptr.is_null() {
        None
    } else {
        match CStr::from_ptr(model_ptr).to_str() {
            Ok(s) if !s.is_empty() => Some(s),
            _ => None,
        }
    };
    match crate::meeting::save_post_process(dir, recap, actions, translated, model) {
        Ok(_) => 0,
        Err(e) => {
            log(&format!("[Meeting] save_post_process: {}", e));
            -1
        }
    }
}

/// Mark the meetings a crash left behind (`.recording` marker, not the live
/// meeting) as `interrupted`, once, and return them as a JSON array of
/// {id, dir, transcript_size_bytes}. Hosts call it at launch and tell the
/// user the audio is saved and can be transcribed again. Returns the byte
/// length of the JSON, or -1 on a bad buffer.
///
/// # Safety
/// `out_buf` must be a valid writable buffer of `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_meeting_recover_interrupted(
    out_buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    let live = MEETING
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|s| s.dir().to_path_buf()));
    let recovered = crate::meeting::recover_interrupted(live.as_deref());
    let json = serde_json::to_string(&recovered).unwrap_or_else(|_| "[]".to_string());
    write_to_buf(&json, out_buf, buf_len)
}

/// Make a meeting from an audio file that was already transcribed (a loaded
/// file, a Telegram voice note): the folder, `transcripts.txt`, the audio
/// copy and `meta.json`, in the shape a live meeting has. `source_ptr` may be
/// null or empty (no audio to copy). `duration_secs` is the host's probe of
/// the file. Writes the new meeting folder's path to `out_buf` and returns its
/// byte length; -1 bad argument, -2 the folder could not be written.
///
/// # Safety
/// `source_ptr` must be null or a valid NUL-terminated UTF-8 string;
/// `transcript_ptr` a valid one; `out_buf` writable for `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_meeting_import(
    source_ptr: *const c_char,
    transcript_ptr: *const c_char,
    duration_secs: f64,
    out_buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if transcript_ptr.is_null() || out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    let Ok(transcript) = CStr::from_ptr(transcript_ptr).to_str() else {
        return -1;
    };
    if transcript.trim().is_empty() || !duration_secs.is_finite() || duration_secs < 0.0 {
        return -1;
    }
    let source = if source_ptr.is_null() {
        ""
    } else {
        CStr::from_ptr(source_ptr).to_str().unwrap_or("")
    };
    let source = (!source.is_empty()).then(|| std::path::Path::new(source));
    let Some(root) = crate::meetings_dir() else {
        return -2;
    };
    if let Err(e) = std::fs::create_dir_all(&root) {
        log(&format!("[Meeting] import: meetings dir: {e}"));
        return -2;
    }
    match crate::meeting::import_from_file(&root, source, transcript, duration_secs) {
        Ok(dir) => write_to_buf(&dir.to_string_lossy(), out_buf, buf_len),
        Err(e) => {
            log(&format!("[Meeting] import failed: {e}"));
            -2
        }
    }
}

/// Record that a meeting's recap is running (`status` 0) or failed
/// (`status` 1, `reason_ptr` says why, cut to 200 chars). `saved` is written
/// with the recap by `dimmy_meeting_save_post_process`. Returns 0, or -1 on a
/// bad argument.
///
/// # Safety
/// `dir_ptr` must be a valid NUL-terminated UTF-8 string; `reason_ptr` null
/// or one.
#[no_mangle]
pub unsafe extern "C" fn dimmy_meeting_set_recap_status(
    dir_ptr: *const c_char,
    status: c_int,
    reason_ptr: *const c_char,
) -> c_int {
    if dir_ptr.is_null() {
        return -1;
    }
    let Ok(dir) = CStr::from_ptr(dir_ptr).to_str() else {
        return -1;
    };
    let dir = std::path::Path::new(dir);
    if dir.as_os_str().is_empty() || !dir.is_dir() {
        return -1;
    }
    let outcome = match status {
        0 => crate::meeting::RecapOutcome::Pending,
        1 => crate::meeting::RecapOutcome::Failed,
        _ => return -1,
    };
    let reason = if reason_ptr.is_null() {
        ""
    } else {
        CStr::from_ptr(reason_ptr).to_str().unwrap_or("")
    };
    crate::meeting::record_recap(dir, outcome, reason);
    0
}

/// Whether the consent audit log (`consent.jsonl`) holds an event of this
/// kind: 1 yes, 0 no, -1 bad argument. The hosts kept their own copy of
/// "auto-record was confirmed" (a marker file on Windows, UserDefaults on
/// macOS) next to the audit line that already said so.
///
/// # Safety
/// `kind_ptr` must be a valid NUL-terminated UTF-8 string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_consent_has(kind_ptr: *const c_char) -> c_int {
    if kind_ptr.is_null() {
        return -1;
    }
    match CStr::from_ptr(kind_ptr).to_str() {
        Ok(kind) if !kind.is_empty() => crate::consent::has_event(kind) as c_int,
        _ => -1,
    }
}

/// 1 when onboarding was completed on this install, 0 when not. Only the
/// marker counts (an existing config.json does not: the core writes one
/// before onboarding ends).
#[no_mangle]
pub extern "C" fn dimmy_onboarding_done() -> c_int {
    crate::onboarding_marker_exists() as c_int
}

/// Mark onboarding done (`done` 1) or not done (0, "run onboarding again").
/// Returns 0, or -1 when the marker could not be written or removed.
#[no_mangle]
pub extern "C" fn dimmy_onboarding_set_done(done: c_int) -> c_int {
    let r = match done {
        1 => crate::mark_onboarding_done(),
        0 => crate::clear_onboarding_done(),
        _ => return -1,
    };
    match r {
        Ok(()) => 0,
        Err(e) => {
            log(&format!("[Onboarding] marker: {e}"));
            -1
        }
    }
}

/// Set a meeting's title in its meta.json, through the core's one atomic
/// writer. Hosts used to rewrite meta.json themselves. Returns 0, or -1 on
/// a bad argument.
///
/// # Safety
/// `dir_ptr` and `title_ptr` must be valid null-terminated UTF-8 strings.
#[no_mangle]
pub unsafe extern "C" fn dimmy_meeting_set_title(
    dir_ptr: *const c_char,
    title_ptr: *const c_char,
) -> c_int {
    if dir_ptr.is_null() || title_ptr.is_null() {
        return -1;
    }
    let (Ok(dir), Ok(title)) = (
        CStr::from_ptr(dir_ptr).to_str(),
        CStr::from_ptr(title_ptr).to_str(),
    ) else {
        return -1;
    };
    let dir = std::path::Path::new(dir);
    if dir.as_os_str().is_empty() || !dir.is_dir() {
        return -1;
    }
    crate::meeting::update_meeting_meta_title(dir, title.trim());
    0
}

/// Return JSON array of meeting sessions left with a `.recording`
/// marker (i.e. crashed before clean stop). UI surfaces this as a
/// "recover meeting?" prompt at startup. Returns the byte length of
/// the JSON, or -1 on buffer-too-small.
///
/// # Safety
/// `out_buf` must be a valid writable buffer of `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_meeting_list_orphans(out_buf: *mut c_char, buf_len: c_int) -> c_int {
    if out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    let arr = crate::meeting::list_orphans();
    let json = serde_json::to_string(&arr).unwrap_or_else(|_| "[]".to_string());
    write_to_buf(&json, out_buf, buf_len)
}

/// Returns 1 if a meeting recording is currently active (between
/// dimmy_meeting_start and _stop), 0 otherwise. Used by the C#/Swift
/// host to gate the dictation hotkey: starting a parallel recording
/// while a meeting is in flight would corrupt both sessions because
/// they share the cpal audio buffer.
#[no_mangle]
pub extern "C" fn dimmy_meeting_is_active() -> c_int {
    meeting_is_active() as c_int
}

/// Directory of the LIVE meeting, or empty when none is recording.
///
/// The host needs this to REJOIN a recording in progress. Its live
/// transcript is built from `meeting_chunk` events, so a window opened
/// after the meeting started has nothing: it used to clear the pane and
/// show a placeholder while the text so far sat in `transcripts.txt` on
/// disk, flushed line by line. Knowing the directory lets it read that
/// back immediately instead of waiting for the next chunk -- up to 30 s
/// now that the window is 30 s.
///
/// Writes a UTF-8 path into `out_buf`, returns the byte count, 0 when no
/// meeting is live, -1 on a bad buffer.
#[no_mangle]
pub extern "C" fn dimmy_meeting_active_dir(out_buf: *mut c_char, buf_len: c_int) -> c_int {
    let dir = MEETING
        .lock()
        .map(|g| {
            g.as_ref()
                .map(|m| m.dir().to_string_lossy().to_string())
                .unwrap_or_default()
        })
        .unwrap_or_default();
    write_to_buf(&dir, out_buf, buf_len)
}

/// Internal (Rust-side) meeting-active probe. Same source of truth as
/// `dimmy_meeting_is_active`, exposed for core modules (e.g. the audio
/// worker's long-dictation guardrail) that must NOT trip on a meeting —
/// a meeting's `audio_buffer` also grows unbounded by design (the worker
/// tracks `samples_written` against it rather than draining), so any
/// buffer-size guard has to skip while a meeting is live.
pub fn meeting_is_active() -> bool {
    MEETING.lock().map(|g| g.is_some()).unwrap_or(false)
}

/// Is a DICTATION recording live right now? Reads the same `recording`
/// flag `dimmy_start_recording` sets and `dimmy_stop_recording` clears.
/// Meetings never touch that flag (dictation is blocked with rc -7 while
/// a meeting runs), so this is false for the ENTIRE lifetime of a
/// meeting — including the microseconds inside `dimmy_meeting_stop`
/// after `MEETING.take()` where `meeting_is_active()` already reads
/// false but the shared buffer still holds the whole meeting. Gating
/// the long-dictation guardrail on this kills the spurious
/// `dictation.max_duration` that fired on every >10-min meeting stop
/// (burned 2026-07-03). Pre-init → false.
pub fn dictation_recording_active() -> bool {
    GLOBAL_STATE
        .get()
        .and_then(|st| st.recording.lock().ok().map(|r| *r))
        .unwrap_or(false)
}

/// Pause the in-flight meeting. While paused, the meeting worker
/// stops draining the audio buffers, stops writing to the WAV files,
/// and stops emitting STT chunks. cpal callbacks keep firing — we
/// don't bounce the streams (avoids a device-acquisition race on
/// resume). On resume, the worker advances its write/read cursors
/// past the paused window so the gap doesn't end up in the audio or
/// transcript timeline; a `[paused N ms]` marker lands in
/// transcripts.txt at the seam so the recap LLM sees the gap.
///
/// Returns:
///   1  state flipped (meeting was running, now paused)
///   0  no-op (meeting was already paused, or no meeting active)
///  -1  internal lock failure
#[no_mangle]
pub extern "C" fn dimmy_meeting_pause() -> c_int {
    match MEETING.lock() {
        Ok(g) => match g.as_ref() {
            Some(s) => {
                if s.pause() {
                    emit_meeting_state_event(true, true);
                    1
                } else {
                    0
                }
            }
            None => 0,
        },
        Err(_) => -1,
    }
}

/// Resume a paused meeting. Idempotent: returns 0 if the meeting
/// wasn't paused. See dimmy_meeting_pause for the gap-skip semantics.
#[no_mangle]
pub extern "C" fn dimmy_meeting_resume() -> c_int {
    match MEETING.lock() {
        Ok(g) => match g.as_ref() {
            Some(s) => {
                if s.resume() {
                    emit_meeting_state_event(true, false);
                    1
                } else {
                    0
                }
            }
            None => 0,
        },
        Err(_) => -1,
    }
}

/// Returns 1 if the active meeting is paused, 0 otherwise (including
/// no meeting active).
#[no_mangle]
pub extern "C" fn dimmy_meeting_is_paused() -> c_int {
    match MEETING.lock() {
        Ok(g) => match g.as_ref() {
            Some(s) => s.is_paused() as c_int,
            None => 0,
        },
        Err(_) => 0,
    }
}

// ── Custom dictionary (user vocabulary) ────────────────────────────
// User curates a list of words / short phrases that get injected as
// initial-prompt context into every STT call. Boosts recognition of
// names, jargon, brand terms the speech-to-text models would otherwise
// guess phonetically (Wispr Flow-equivalent feature). Lives on disk in
// config.json under `user_dict` so it's portable across machines via
// the same backup path users already have.
//
// Three FFI surfaces here:
//   - dimmy_user_dict_add(word)        — append + dedupe + persist
//   - dimmy_user_dict_remove(word)     — drop matches + persist
//   - dimmy_user_dict_list_json(...)   — read for the settings UI
//
// Bulk replacement (Settings page edit-everything-at-once) still goes
// through `dimmy_set_config_json` with a `user_dict: [...]` field —
// the dedicated add/remove paths exist for the global-hotkey flow so
// a 500-word dict doesn't get re-serialised on every keystroke.

/// Append `word` to the user dictionary if not already present (case-
/// insensitive de-dup). Persists immediately so a crash doesn't lose
/// the addition. Empty / whitespace-only words are rejected without
/// modifying state. Returns:
///   0  added (new word)
///   1  already present (no-op)
///  -1  invalid args (null / non-UTF-8) or persistence failure
///
/// # Safety
/// `word_ptr` must be a valid null-terminated UTF-8 C string. NULL → -1.
#[no_mangle]
pub unsafe extern "C" fn dimmy_user_dict_add(word_ptr: *const c_char) -> c_int {
    if word_ptr.is_null() {
        return -1;
    }
    let word = match unsafe { CStr::from_ptr(word_ptr) }.to_str() {
        Ok(s) => s.trim().to_string(),
        Err(_) => return -1,
    };
    if word.is_empty() {
        return -1;
    }
    let st = state();
    let mut already_present = false;
    if let Ok(mut d) = st.user_dict.lock() {
        if d.iter().any(|w| w.eq_ignore_ascii_case(&word)) {
            already_present = true;
        } else {
            d.push(word.clone());
        }
    } else {
        return -1;
    }
    if !already_present {
        if let Ok(cfg) = crate::snapshot_config(st) {
            save_config_file(&cfg);
        } else {
            return -1;
        }
        log(&format!(
            "[UserDict] added '{}' ({} chars)",
            word,
            word.len()
        ));
        0
    } else {
        log(&format!("[UserDict] '{}' already present — no-op", word));
        1
    }
}

/// Remove `word` from the user dictionary (case-insensitive match).
/// Persists immediately. Returns the count of entries dropped (0 = no
/// match), or -1 on invalid args / lock failure / persistence failure.
///
/// # Safety
/// `word_ptr` must be a valid null-terminated UTF-8 C string. NULL → -1.
#[no_mangle]
pub unsafe extern "C" fn dimmy_user_dict_remove(word_ptr: *const c_char) -> c_int {
    if word_ptr.is_null() {
        return -1;
    }
    let word = match unsafe { CStr::from_ptr(word_ptr) }.to_str() {
        Ok(s) => s.trim().to_string(),
        Err(_) => return -1,
    };
    if word.is_empty() {
        return -1;
    }
    let st = state();
    let removed_count = match st.user_dict.lock() {
        Ok(mut d) => {
            let before = d.len();
            d.retain(|w| !w.eq_ignore_ascii_case(&word));
            (before - d.len()) as c_int
        }
        Err(_) => return -1,
    };
    if removed_count > 0 {
        if let Ok(cfg) = crate::snapshot_config(st) {
            save_config_file(&cfg);
        } else {
            return -1;
        }
        log(&format!(
            "[UserDict] removed '{}' ({} entries)",
            word, removed_count
        ));
    }
    removed_count
}

/// Write the current dictionary to `out_buf` as a JSON array of
/// strings (e.g. `["foobar","Notion","ROM-O"]`). Returns the byte
/// length written, -1 on invalid args / lock failure, or -2 if the
/// JSON exceeds `buf_len` (caller should retry with a larger buffer).
///
/// # Safety
/// `out_buf` must be a valid writable buffer of `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_user_dict_list_json(out_buf: *mut c_char, buf_len: c_int) -> c_int {
    if out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    let st = state();
    let json = match st.user_dict.lock() {
        Ok(d) => match serde_json::to_string(&*d) {
            Ok(j) => j,
            Err(_) => return -1,
        },
        Err(_) => return -1,
    };
    // Honour the documented contract: -2 when the buffer is too small,
    // so the C# / Swift wrappers can retry with a larger one instead of
    // silently receiving a truncated, invalid JSON array. `write_to_buf`
    // alone would truncate to `buf_len - 1` and return that length,
    // which the caller would then try to `JSON.parse` and crash on.
    if json.len() + 1 > buf_len as usize {
        return -2;
    }
    write_to_buf(&json, out_buf, buf_len)
}

// ── Claude Code (subscription login) ──────────────────────────────
// Use the user's Anthropic Pro / Team / Max subscription for LLM
// calls instead of consuming API-key credits. Delegates auth to
// Anthropic's official `claude` CLI (which handles browser-based
// OAuth) and dispatches every LLM call through a subprocess. See
// `core/src/claude_code.rs` for the full design.

/// Probe local Claude Code state. Returns:
///   0 = ready  (binary installed + credentials present)
///   1 = installed but not logged in
///   2 = not installed
///  -1 = lock/IO failure during probe
#[no_mangle]
pub extern "C" fn dimmy_claude_code_status() -> c_int {
    let s = crate::claude_code::status();
    crate::telemetry::track(crate::telemetry::Event::ClaudeCodeStatusProbed {
        status: crate::claude_code::status_label(&s),
    });
    s.as_code()
}

/// Diagnostic snapshot of the CLI-detection path search. JSON with
/// every candidate path tried, which existed, whether the login-
/// shell fallback resolved one, and whether credentials are
/// readable. Used by the Settings → About → "Diagnostics" button
/// to surface why detection failed (most common: GUI app PATH
/// doesn't include the user's Node-manager bin dir).
///
/// Returns bytes written, or -1 on null buf / -2 on too-small buf.
///
/// # Safety
/// `out_buf` must be a valid writable buffer of `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_claude_code_diagnostics(
    out_buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    let json = crate::claude_code::diagnostics_json();
    if json.len() + 1 > buf_len as usize {
        return -2;
    }
    write_to_buf(&json, out_buf, buf_len)
}

/// Return the resolved Claude Code binary path into `out_buf` (as
/// a NUL-terminated UTF-8 string). Length of bytes written (without
/// NUL) on success, 0 if not installed, -1 on invalid args / too-
/// small buffer.
///
/// # Safety
/// `out_buf` must be a valid writable buffer of `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_claude_code_binary_path(
    out_buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    match crate::claude_code::detect_binary() {
        Some(p) => {
            let s = p.to_string_lossy().to_string();
            if s.len() + 1 > buf_len as usize {
                return -1;
            }
            write_to_buf(&s, out_buf, buf_len)
        }
        None => 0,
    }
}

/// Spawn `claude /login` so the user can authenticate via browser.
/// Detached subprocess — returns 0 once the spawn succeeded, -1 on
/// missing binary, -2 on spawn failure. The actual login completion
/// is detected by polling `dimmy_claude_code_status()` from the host.
#[no_mangle]
pub extern "C" fn dimmy_claude_code_spawn_login() -> c_int {
    match crate::claude_code::spawn_login() {
        Ok(()) => 0,
        Err(crate::claude_code::ClaudeCodeError::NotInstalled) => -1,
        Err(_) => -2,
    }
}

/// Run a small "ping" round-trip through the local `claude` CLI to
/// verify the subprocess can dispatch a real call. The host uses this
/// for the Settings "Test connection" button — gives the user a
/// concrete success signal that the binary works, the credentials
/// are alive, and a sample request completes within ~15 s.
///
/// The prompt is hard-coded to `"reply with the single word: pong"`
/// so the user's recent transcripts can NEVER end up on the wire
/// here — the test is observably content-free.
///
/// Returns the elapsed milliseconds on success (always > 0). Negative
/// values are categorical error codes:
///   -1 = not installed (binary missing)
///   -2 = not logged in (credentials missing)
///   -3 = subprocess spawn failure (OS-level)
///   -4 = invocation timeout (10 s ceiling)
///   -5 = non-zero exit from `claude`
///   -6 = stdout was not valid UTF-8
///
/// Side-effect: emits `claude_code.invocation` with kind="test" so
/// dashboards can distinguish ping invocations from real recap /
/// rewrite calls.
#[no_mangle]
pub extern "C" fn dimmy_claude_code_ping() -> c_int {
    use crate::claude_code::{error_category, ClaudeCodeError};
    let started = std::time::Instant::now();
    let result = crate::claude_code::run_blocking(
        "reply with the single word: pong",
        "",
        std::time::Duration::from_secs(15),
        true,
    );
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let (success, category) = match &result {
        Ok(_) => (true, "ok"),
        Err(e) => (false, error_category(e)),
    };
    crate::telemetry::track(crate::telemetry::Event::ClaudeCodeInvocation {
        kind: "test",
        processing_ms_bucket: crate::telemetry::sanitize::bucket_processing_ms(elapsed_ms),
        success,
        error_category: category,
    });
    match result {
        Ok(_) => {
            // Clamp to fit i32; a successful round-trip well under
            // 60 s never overflows but keep the contract explicit.
            let ms = elapsed_ms.min(i32::MAX as u64) as c_int;
            // Never return 0 from success — the host distinguishes
            // success-with-zero-elapsed from error states.
            ms.max(1)
        }
        Err(ClaudeCodeError::NotInstalled) => -1,
        Err(ClaudeCodeError::NotLoggedIn) => -2,
        Err(ClaudeCodeError::Spawn(_)) => -3,
        Err(ClaudeCodeError::Timeout) => -4,
        Err(ClaudeCodeError::NonZeroExit { .. }) => -5,
        Err(ClaudeCodeError::InvalidUtf8) => -6,
    }
}

/// Probe for a Node.js install. Returns a JSON envelope the setup
/// wizard binds to:
/// ```json
/// {
///   "found": true,
///   "path": "/opt/homebrew/bin/node",
///   "version": "22.5.1",
///   "major": 22,
///   "meets_minimum": true
/// }
/// ```
/// `meets_minimum` checks `major >= 18` — the minimum runtime version
/// claude-code requires; under it `npm install -g @anthropic-ai/claude-code`
/// fails with EBADENGINE and the wizard surfaces "please upgrade".
///
/// When Node isn't found: `{"found": false}` (other fields omitted).
///
/// # Safety
/// `out_buf` must be a valid writable buffer of `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_claude_code_node_status(
    out_buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    const MIN_NODE_MAJOR: u32 = 18;
    let json = match crate::claude_code::detect_node_binary() {
        Some(path) => {
            let version = crate::claude_code::node_version();
            let major = version
                .as_deref()
                .and_then(crate::claude_code::parse_node_major);
            let meets = major.map(|m| m >= MIN_NODE_MAJOR).unwrap_or(false);
            serde_json::json!({
                "found": true,
                "path": path.to_string_lossy(),
                "version": version,
                "major": major,
                "meets_minimum": meets,
            })
        }
        None => serde_json::json!({ "found": false }),
    };
    write_to_buf(&json.to_string(), out_buf, buf_len)
}

/// Invalidate every cached binary lookup (claude + node) and return
/// the fresh `dimmy_claude_code_status()` code. Used by the setup
/// wizard's "I installed it, recheck" buttons after the user reports
/// an install completed — without this, Dimmy keeps the stale "not
/// found" answer until restart because `detect_binary()` caches its
/// first negative result for the process lifetime.
#[no_mangle]
pub extern "C" fn dimmy_claude_code_recheck() -> c_int {
    crate::claude_code::clear_cache();
    let s = crate::claude_code::status();
    s.as_code()
}

// ── Codex (OpenAI / ChatGPT subscription) CLI bridge ───────────────
// Direct mirror of the Claude Code FFI above. Same integer contracts so
// the C# / Swift hosts can share the status-card logic.

/// Probe local Codex state. 0 = ready, 1 = installed-not-logged-in,
/// 2 = not installed.
#[no_mangle]
pub extern "C" fn dimmy_codex_status() -> c_int {
    let s = crate::codex::status();
    crate::telemetry::track(crate::telemetry::Event::CodexStatusProbed {
        status: crate::codex::status_label(&s),
    });
    s.as_code()
}

/// Diagnostic snapshot of the Codex CLI-detection path search.
/// Returns bytes written, -1 on null buf, -2 on too-small buf.
///
/// # Safety
/// `out_buf` must be a valid writable buffer of `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_codex_diagnostics(out_buf: *mut c_char, buf_len: c_int) -> c_int {
    if out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    let json = crate::codex::diagnostics_json();
    if json.len() + 1 > buf_len as usize {
        return -2;
    }
    write_to_buf(&json, out_buf, buf_len)
}

/// Resolved Codex binary path into `out_buf`. Length on success, 0 if
/// not installed, -1 on invalid args / too-small buffer.
///
/// # Safety
/// `out_buf` must be a valid writable buffer of `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_codex_binary_path(out_buf: *mut c_char, buf_len: c_int) -> c_int {
    if out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    match crate::codex::detect_binary() {
        Some(p) => {
            let s = p.to_string_lossy().to_string();
            if s.len() + 1 > buf_len as usize {
                return -1;
            }
            write_to_buf(&s, out_buf, buf_len)
        }
        None => 0,
    }
}

/// Spawn `codex login` so the user authenticates with ChatGPT via
/// browser. 0 = spawned, -1 = missing binary, -2 = spawn failure.
#[no_mangle]
pub extern "C" fn dimmy_codex_spawn_login() -> c_int {
    match crate::codex::spawn_login() {
        Ok(()) => 0,
        Err(crate::codex::CodexError::NotInstalled) => -1,
        Err(_) => -2,
    }
}

/// "Test connection" round-trip through `codex exec`. Returns elapsed
/// ms on success (> 0). Negative = categorical error:
///   -1 not installed, -2 not logged in, -3 spawn failure,
///   -4 timeout, -5 non-zero exit, -6 stdout not UTF-8.
/// The prompt is hard-coded ("reply with the single word: pong") so no
/// user content can reach the wire here.
#[no_mangle]
pub extern "C" fn dimmy_codex_ping() -> c_int {
    use crate::codex::{error_category, CodexError};
    let started = std::time::Instant::now();
    let result = crate::codex::run_blocking(
        "reply with the single word: pong",
        "",
        std::time::Duration::from_secs(30),
    );
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let (success, category) = match &result {
        Ok(_) => (true, "ok"),
        Err(e) => (false, error_category(e)),
    };
    crate::telemetry::track(crate::telemetry::Event::CodexInvocation {
        kind: "test",
        processing_ms_bucket: crate::telemetry::sanitize::bucket_processing_ms(elapsed_ms),
        success,
        error_category: category,
    });
    match result {
        Ok(_) => (elapsed_ms.min(i32::MAX as u64) as c_int).max(1),
        Err(CodexError::NotInstalled) => -1,
        Err(CodexError::NotLoggedIn) => -2,
        Err(CodexError::Spawn(_)) => -3,
        Err(CodexError::Timeout) => -4,
        Err(CodexError::NonZeroExit { .. }) => -5,
        Err(CodexError::InvalidUtf8) => -6,
    }
}

/// Invalidate the cached Codex binary lookup + return the fresh
/// `dimmy_codex_status()` code. Used by the Settings "recheck" button.
#[no_mangle]
pub extern "C" fn dimmy_codex_recheck() -> c_int {
    crate::codex::clear_cache();
    crate::codex::status().as_code()
}

// ── Kimi Code CLI (Kimi membership) bridge ─────────────────────────
// Same integer contracts as the Codex block above so the hosts reuse the
// status-card logic. Transport is `kimi acp`; see kimi_cli.rs.

/// Probe local Kimi CLI state. 0 = ready, 1 = installed-not-signed-in,
/// 2 = not installed. Spawns nothing.
#[no_mangle]
pub extern "C" fn dimmy_kimi_status() -> c_int {
    let s = crate::kimi_cli::status();
    crate::telemetry::track(crate::telemetry::Event::KimiCliStatusProbed {
        status: crate::kimi_cli::status_label(&s),
    });
    s.as_code()
}

/// Path search trace + credential / Git Bash presence, as JSON.
/// Bytes written, -1 on null buf, -2 on too-small buf.
///
/// # Safety
/// `out_buf` must be a valid writable buffer of `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_kimi_diagnostics(out_buf: *mut c_char, buf_len: c_int) -> c_int {
    if out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    let json = crate::kimi_cli::diagnostics_json();
    if json.len() + 1 > buf_len as usize {
        return -2;
    }
    write_to_buf(&json, out_buf, buf_len)
}

/// Resolved `kimi` path into `out_buf`. Length on success, 0 if not
/// installed, -1 on invalid args / too-small buffer.
///
/// # Safety
/// `out_buf` must be a valid writable buffer of `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_kimi_binary_path(out_buf: *mut c_char, buf_len: c_int) -> c_int {
    if out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    match crate::kimi_cli::detect_binary() {
        Some(p) => {
            let s = p.to_string_lossy().to_string();
            if s.len() + 1 > buf_len as usize {
                return -1;
            }
            write_to_buf(&s, out_buf, buf_len)
        }
        None => 0,
    }
}

/// The vendor install command for this OS (PowerShell on Windows, a
/// shell line elsewhere), for the setup wizard. Bytes written, -1 on bad
/// args / too-small buffer.
///
/// # Safety
/// `out_buf` must be a valid writable buffer of `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_kimi_install_command(out_buf: *mut c_char, buf_len: c_int) -> c_int {
    if out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    let cmd = crate::kimi_cli::install_command();
    if cmd.len() + 1 > buf_len as usize {
        return -1;
    }
    write_to_buf(cmd, out_buf, buf_len)
}

/// 1 when the Kimi CLI's shell is available (Git Bash on Windows; always
/// 1 elsewhere), 0 when the wizard must install Git for Windows first.
#[no_mangle]
pub extern "C" fn dimmy_kimi_git_bash_present() -> c_int {
    crate::kimi_cli::git_bash_present() as c_int
}

/// Spawn `kimi login` (device-code sign-in) in a visible terminal.
/// 0 = spawned, -1 = not installed, -2 = spawn failure.
#[no_mangle]
pub extern "C" fn dimmy_kimi_spawn_login() -> c_int {
    match crate::kimi_cli::spawn_login() {
        Ok(()) => 0,
        Err(crate::kimi_cli::KimiError::NotInstalled) => -1,
        Err(_) => -2,
    }
}

/// "Test connection" through `kimi acp` with a fixed prompt (no user
/// content). Elapsed ms on success (> 0). Negative = category:
///   -1 not installed, -2 not signed in, -3 spawn, -4 timeout,
///   -5 protocol, -6 reported (usage limit, …), -7 refused, -8 empty.
#[no_mangle]
pub extern "C" fn dimmy_kimi_ping() -> c_int {
    use crate::kimi_cli::{error_category, KimiError};
    let started = std::time::Instant::now();
    let result = crate::kimi_cli::run_blocking(
        "reply with the single word: pong",
        "",
        std::time::Duration::from_secs(60),
        true,
    );
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let (success, category) = match &result {
        Ok(_) => (true, "ok"),
        Err(e) => (false, error_category(e)),
    };
    crate::telemetry::track(crate::telemetry::Event::KimiCliInvocation {
        kind: "test",
        processing_ms_bucket: crate::telemetry::sanitize::bucket_processing_ms(elapsed_ms),
        success,
        error_category: category,
    });
    match result {
        Ok(_) => (elapsed_ms.min(i32::MAX as u64) as c_int).max(1),
        Err(KimiError::NotInstalled) => -1,
        Err(KimiError::NotLoggedIn) => -2,
        Err(KimiError::Spawn(_)) => -3,
        Err(KimiError::Timeout) => -4,
        Err(KimiError::Protocol(_)) => -5,
        Err(KimiError::Reported { .. }) => -6,
        Err(KimiError::Refused) => -7,
        Err(KimiError::Empty) => -8,
    }
}

/// The models this account's plan serves, as JSON
/// `[{"id": "kimi-code/k3", "name": "K3"}, …]`, read from a throwaway
/// session. Bytes written; -1 bad args, -2 buffer too small, -3 not
/// installed / not signed in, -4 the CLI failed. Blocks up to 30 s: call
/// it off the UI thread.
///
/// # Safety
/// `out_buf` must be a valid writable buffer of `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_kimi_models_json(out_buf: *mut c_char, buf_len: c_int) -> c_int {
    use crate::kimi_cli::KimiError;
    if out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    let models = match crate::kimi_cli::list_models(std::time::Duration::from_secs(30)) {
        Ok(m) => m,
        Err(KimiError::NotInstalled | KimiError::NotLoggedIn) => return -3,
        Err(_) => return -4,
    };
    let json = serde_json::Value::Array(
        models
            .into_iter()
            .map(|(id, name)| serde_json::json!({ "id": id, "name": name }))
            .collect(),
    )
    .to_string();
    if json.len() + 1 > buf_len as usize {
        return -2;
    }
    write_to_buf(&json, out_buf, buf_len)
}

/// Drop the cached binary lookup and return a fresh `dimmy_kimi_status()`.
#[no_mangle]
pub extern "C" fn dimmy_kimi_recheck() -> c_int {
    crate::kimi_cli::clear_cache();
    crate::kimi_cli::status().as_code()
}

// ── Kimi Code MCP bridge (Kimi CLI + Kimi Code Desktop) ───────────
// Registers `dimmy-mcp` in `~/.kimi-code/mcp.json`. See kimi_mcp.rs.

/// `{"kimi_found","registered","binary_exists","config_path"}` as JSON.
/// Bytes written, -1 on null buf, -2 on too-small buf.
///
/// # Safety
/// `out_buf` must be a valid writable buffer of `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_kimi_mcp_status(out_buf: *mut c_char, buf_len: c_int) -> c_int {
    if out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    let json = crate::kimi_mcp::status_json(crate::config_dir_name());
    if json.len() + 1 > buf_len as usize {
        return -2;
    }
    write_to_buf(&json, out_buf, buf_len)
}

/// Register `binary_path` (the host's `dimmy-mcp`) with Kimi Code.
/// 0 = done, -1 bad args / no home dir, -2 binary missing,
/// -3 `mcp.json` is not valid JSON (left untouched), -4 write failed.
///
/// # Safety
/// `binary_path` must be a valid null-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_kimi_mcp_install(binary_path: *const c_char) -> c_int {
    use crate::kimi_mcp::McpError;
    if binary_path.is_null() {
        return -1;
    }
    let path = match unsafe { CStr::from_ptr(binary_path) }.to_str() {
        Ok(s) if !s.is_empty() => s,
        _ => return -1,
    };
    // Compile-time namespace, as for Claude Desktop: see dimmy_claude_desktop_install.
    let (rc, kind) =
        match crate::kimi_mcp::install(std::path::Path::new(path), crate::config_dir_name()) {
            Ok(()) => return 0,
            Err(McpError::NoHome) => (-1, "no_home"),
            Err(McpError::BinaryMissing) => (-2, "binary_missing"),
            Err(McpError::Unreadable) => (-3, "config_unreadable"),
            Err(McpError::WriteFailed) => (-4, "write_failed"),
        };
    crate::telemetry::report(
        crate::telemetry::Subsystem::Integration,
        kind,
        "kimi_mcp",
        "",
    );
    rc
}

/// Remove our entry from `~/.kimi-code/mcp.json`. 1 removed, 0 nothing to
/// remove, -1 no home dir, -3 file not valid JSON, -4 write failed.
#[no_mangle]
pub extern "C" fn dimmy_kimi_mcp_uninstall() -> c_int {
    use crate::kimi_mcp::McpError;
    match crate::kimi_mcp::uninstall(crate::config_dir_name()) {
        Ok(true) => 1,
        Ok(false) => 0,
        Err(McpError::NoHome) => -1,
        Err(McpError::BinaryMissing) => -2,
        Err(McpError::Unreadable) => -3,
        Err(McpError::WriteFailed) => -4,
    }
}

// ── Gemini CLI (Google account) bridge ───────────────────
// Direct mirror of the Codex FFI above, same integer contracts, so the
// hosts reuse the status-card logic for all three CLI backends.

/// Probe local Gemini CLI state. 0 = ready, 1 = installed-not-signed-in,
/// 2 = not installed.
#[no_mangle]
pub extern "C" fn dimmy_gemini_cli_status() -> c_int {
    let s = crate::gemini_cli::status();
    crate::telemetry::track(crate::telemetry::Event::GeminiCliStatusProbed {
        status: crate::gemini_cli::status_label(&s),
    });
    s.as_code()
}

/// Diagnostic snapshot of the Gemini CLI-detection path search.
/// Returns bytes written, -1 on null buf, -2 on too-small buf.
///
/// # Safety
/// `out_buf` must be a valid writable buffer of `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_gemini_cli_diagnostics(
    out_buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    let json = crate::gemini_cli::diagnostics_json();
    if json.len() + 1 > buf_len as usize {
        return -2;
    }
    write_to_buf(&json, out_buf, buf_len)
}

/// Resolved `gemini` binary path into `out_buf`. Length on success, 0 if
/// not installed, -1 on invalid args / too-small buffer.
///
/// # Safety
/// `out_buf` must be a valid writable buffer of `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_gemini_cli_binary_path(
    out_buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    match crate::gemini_cli::detect_binary() {
        Some(p) => {
            let s = p.to_string_lossy().to_string();
            if s.len() + 1 > buf_len as usize {
                return -1;
            }
            write_to_buf(&s, out_buf, buf_len)
        }
        None => 0,
    }
}

/// Spawn the Gemini CLI in a terminal so the user signs in with Google
/// via browser. 0 = spawned, -1 = missing binary, -2 = spawn failure.
#[no_mangle]
pub extern "C" fn dimmy_gemini_cli_spawn_login() -> c_int {
    match crate::gemini_cli::spawn_login() {
        Ok(()) => 0,
        Err(crate::gemini_cli::GeminiError::NotInstalled) => -1,
        Err(_) => -2,
    }
}

/// "Test connection" round-trip through the Gemini CLI. Returns elapsed
/// ms on success (> 0). Negative = categorical error:
///   -1 not installed, -2 not signed in, -3 spawn failure, -4 timeout,
///   -5 non-zero exit, -6 stdout not UTF-8, -7 the CLI reported an error
///   (quota, model), -8 empty response.
/// The prompt is hard-coded ("reply with the single word: pong") so no
/// user content can reach the wire here.
#[no_mangle]
pub extern "C" fn dimmy_gemini_cli_ping() -> c_int {
    use crate::gemini_cli::{error_category, GeminiError};
    let started = std::time::Instant::now();
    let result = crate::gemini_cli::run_blocking(
        "reply with the single word: pong",
        "",
        std::time::Duration::from_secs(60),
    );
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let (success, category) = match &result {
        Ok(_) => (true, "ok"),
        Err(e) => (false, error_category(e)),
    };
    if let Ok(mut g) = GEMINI_LAST_ERROR.lock() {
        // Only the CLI's own report is retained. Every other variant's
        // Display is redacted precisely because it could carry a path or
        // a transcript fragment, and this string reaches the UI.
        *g = match &result {
            Err(GeminiError::Reported(msg)) => msg.clone(),
            _ => String::new(),
        };
    }
    crate::telemetry::track(crate::telemetry::Event::GeminiCliInvocation {
        kind: "test",
        processing_ms_bucket: crate::telemetry::sanitize::bucket_processing_ms(elapsed_ms),
        success,
        error_category: category,
    });
    match result {
        Ok(_) => (elapsed_ms.min(i32::MAX as u64) as c_int).max(1),
        Err(GeminiError::NotInstalled) => -1,
        Err(GeminiError::NotLoggedIn) => -2,
        Err(GeminiError::Spawn(_)) => -3,
        Err(GeminiError::Timeout) => -4,
        Err(GeminiError::NonZeroExit { .. }) => -5,
        Err(GeminiError::InvalidUtf8) => -6,
        Err(GeminiError::Reported(_)) => -7,
        Err(GeminiError::EmptyResponse) => -8,
    }
}

/// The CLI's own message from the last ping, for the -7 case. Kept out
/// of the integer contract because it is the one Gemini error a user can
/// act on: "you have used your 1000 requests today" is advice, "-7" is
/// not. Returns bytes written, 0 when there is nothing to report.
///
/// # Safety
/// `out_buf` must be a valid writable buffer of `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_gemini_cli_last_error(
    out_buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    let msg = GEMINI_LAST_ERROR
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    if msg.is_empty() {
        return 0;
    }
    write_to_buf(&msg, out_buf, buf_len)
}

/// Invalidate the cached Gemini binary lookup + return the fresh
/// `dimmy_gemini_cli_status()` code. Used by the Settings "recheck"
/// button and by the wizard after the user installs or signs in.
#[no_mangle]
pub extern "C" fn dimmy_gemini_cli_recheck() -> c_int {
    crate::gemini_cli::clear_cache();
    crate::gemini_cli::status().as_code()
}

// ── Claude Desktop MCP bridge ──────────────────────────────────────
// Counterpart to the standalone `dimmy-mcp` binary (mcp-server/). The
// wizard flow needs to detect the Claude Desktop install, patch the
// user's `claude_desktop_config.json` to register our binary, and
// expose heartbeat + recent-call telemetry so the Settings card can
// render a live status. See `core/src/claude_desktop.rs` for the
// detection + patch logic, and `mcp-server/` for the binary itself.

/// One-shot status snapshot for the Settings card + wizard. JSON:
/// ```json
/// {
///   "installed": true,
///   "install_path": "/Applications/Claude.app",
///   "config_path": "/Users/k/Library/Application Support/Claude/claude_desktop_config.json",
///   "config_patched": true,
///   "entry_command": "/Applications/Dimmy.app/.../dimmy-mcp",
///   "heartbeat_age_secs": 12,
///   "last_call": { "tool": "dimmy_get_recent_meetings", "ago_secs": 47, "ok": true }
/// }
/// ```
/// Missing pieces are omitted, never null — keeps the UI binding
/// simple ("field present" ⇔ "fact known").
///
/// # Safety
/// `out_buf` must be a valid writable buffer of `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_claude_desktop_status(
    out_buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    // Compile-time namespace (see `_install`) — must match the dir the
    // extension was installed under, else status reports "not installed"
    // on staging even when it is.
    let namespace = crate::config_dir_name().to_string();

    let install = crate::claude_desktop::detect_claude_desktop();
    let ext_dir = crate::claude_desktop::extensions_root()
        .map(|r| r.join(crate::claude_desktop::extension_id(&namespace)));
    let manifest = crate::claude_desktop::read_installed_manifest(&namespace);
    let enabled = crate::claude_desktop::is_extension_enabled(&namespace);

    let mut obj = serde_json::Map::new();
    obj.insert("installed".into(), install.is_some().into());
    if let Some(p) = &install {
        obj.insert(
            "install_path".into(),
            p.to_string_lossy().into_owned().into(),
        );
    }
    if let Some(p) = &ext_dir {
        obj.insert(
            "extension_path".into(),
            p.to_string_lossy().into_owned().into(),
        );
    }
    // `config_patched` is the legacy field name from the previous
    // wizard era; we keep it as a host-side compat alias meaning
    // "Dimmy is registered with Claude" so the C#/Swift bindings
    // don't have to coordinate-rename. `extension_installed` is the
    // new canonical field.
    obj.insert("config_patched".into(), manifest.is_some().into());
    obj.insert("extension_installed".into(), manifest.is_some().into());
    obj.insert("extension_enabled".into(), enabled.into());
    if let Some(m) = &manifest {
        if let Some(v) = m.get("version").and_then(|v| v.as_str()) {
            obj.insert("extension_version".into(), v.to_string().into());
        }
        if let Some(cmd) = m
            .pointer("/server/mcp_config/command")
            .and_then(|v| v.as_str())
        {
            obj.insert("entry_command".into(), cmd.to_string().into());
        }
    }

    // Heartbeat + last-call live in our own config dir (where the
    // dimmy-mcp binary writes them), not Claude's. Resolve via the
    // same helper the rest of FFI uses.
    if let Some(dir) = crate::config_dir_path() {
        if let Some(hb) = crate::claude_desktop::read_heartbeat(&dir) {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let age = now.saturating_sub(hb.timestamp);
            obj.insert("heartbeat_age_secs".into(), age.into());
        }
        let recent = crate::claude_desktop::read_recent_calls(&dir, 1);
        if let Some(c) = recent.first() {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let ago = now.saturating_sub(c.ts);
            obj.insert(
                "last_call".into(),
                serde_json::json!({
                    "tool": c.tool,
                    "ago_secs": ago,
                    "ok": c.ok,
                    "elapsed_ms": c.elapsed_ms,
                }),
            );
        }
    }

    let json = serde_json::Value::Object(obj).to_string();
    write_to_buf(&json, out_buf, buf_len)
}

/// Install Dimmy as a Claude Desktop extension. `binary_path` must
/// be a NUL-terminated UTF-8 C string pointing at the dimmy-mcp
/// binary on disk; we copy it into the extension dir alongside the
/// manifest + icon. `version_ptr` is the host's version string
/// (env!("CARGO_PKG_VERSION") from the host's own build) — embedded
/// in the manifest so the Claude Connectors UI shows the version
/// next to the entry.
///
/// Returns 0 on success, negative on error:
///   -1 = null arg / invalid UTF-8 / extension root unresolved
///   -2 = binary missing at source path
///   -3 = copy failed (target locked? disk full? permissions?)
///   -4 = manifest/settings write failed
///   -5 = manifest serialization failed
///
/// Side-effect: also wipes any legacy `mcpServers.dimmy` entry
/// inside `claude_desktop_config.json` left over from the
/// patch_config era (in-development period only) so the user ends
/// up with a single source of truth.
///
/// # Safety
/// Both pointers must be valid null-terminated UTF-8 C strings.
#[no_mangle]
pub unsafe extern "C" fn dimmy_claude_desktop_install(
    binary_path: *const c_char,
    version_ptr: *const c_char,
) -> c_int {
    if binary_path.is_null() || version_ptr.is_null() {
        return -1;
    }
    let path_str = match CStr::from_ptr(binary_path).to_str() {
        Ok(s) if !s.is_empty() => s,
        _ => return -1,
    };
    let version_str = match CStr::from_ptr(version_ptr).to_str() {
        Ok(s) if !s.is_empty() => s,
        _ => return -1,
    };
    // MUST be the compile-time `config_dir_name()`, NOT a runtime
    // `std::env::var` read. The .app process has no `DIMMY_CONFIG_NAMESPACE`
    // in its environment at runtime (it's baked at build via `option_env!`),
    // so reading the env here always defaulted to "dimmy" — even on a
    // staging-tester build that writes meetings under `dimmy-staging`. That
    // baked the wrong namespace into the Claude Desktop manifest, so the MCP
    // looked in `dimmy/meetings`, found nothing, and recaps written by Claude
    // (incl. the meeting title) landed in a phantom dir the app never reads.
    let namespace = crate::config_dir_name();
    let (rc, kind) = match crate::claude_desktop::install_extension(
        std::path::Path::new(path_str),
        version_str,
        namespace,
    ) {
        Ok(_) => return 0,
        Err(crate::claude_desktop::InstallError::NoExtensionsRoot) => (-1, "no_extensions_root"),
        Err(crate::claude_desktop::InstallError::BinaryMissing) => (-2, "binary_missing"),
        Err(crate::claude_desktop::InstallError::CopyFailed(_)) => (-3, "copy_failed"),
        Err(crate::claude_desktop::InstallError::WriteFailed(_)) => (-4, "write_failed"),
        Err(crate::claude_desktop::InstallError::ParseFailed(_)) => (-5, "parse_failed"),
    };
    crate::telemetry::report(
        crate::telemetry::Subsystem::Integration,
        kind,
        "claude_desktop",
        "",
    );
    rc
}

/// Update the installed Claude Desktop extension when it is older than
/// this app. Returns 1 if it was refreshed, 0 if there was nothing to do,
/// -1 on a bad argument.
///
/// Hosts call this once at startup, off the UI thread. It does NOT
/// install anything for a user who never connected: the extension is a
/// copy Claude Desktop owns, and connecting on someone's behalf is not
/// ours to decide. It only keeps an existing copy from rotting, which is
/// how a fix in the bridge could ship and reach nobody.
///
/// # Safety
/// Both pointers must be valid null-terminated UTF-8 C strings.
#[no_mangle]
pub unsafe extern "C" fn dimmy_claude_desktop_refresh(
    binary_path: *const c_char,
    version_ptr: *const c_char,
) -> c_int {
    if binary_path.is_null() || version_ptr.is_null() {
        return -1;
    }
    let path_str = match unsafe { CStr::from_ptr(binary_path) }.to_str() {
        Ok(s) if !s.is_empty() => s,
        _ => return -1,
    };
    let version_str = match unsafe { CStr::from_ptr(version_ptr) }.to_str() {
        Ok(s) if !s.is_empty() => s,
        _ => return -1,
    };
    // Same compile-time namespace the install path uses; a runtime env
    // read is wrong here for the reason documented on dimmy_claude_desktop_install.
    let namespace = crate::config_dir_name();
    if crate::claude_desktop::refresh_extension_if_stale(
        std::path::Path::new(path_str),
        version_str,
        namespace,
    ) {
        1
    } else {
        0
    }
}

/// Remove the Dimmy Claude Desktop extension (the dir + its
/// per-extension settings file). Idempotent — returns 1 if a real
/// directory was removed, 0 if there was nothing to remove (no
/// install), negative on error. Same error codes as `_install`.
///
/// Side-effect: also wipes any leftover legacy `mcpServers.dimmy`
/// entry in `claude_desktop_config.json` so the user ends up with
/// a clean state regardless of which wizard era they installed in.
#[no_mangle]
pub extern "C" fn dimmy_claude_desktop_uninstall() -> c_int {
    // Same compile-time namespace as `_install` — see the note there.
    let namespace = crate::config_dir_name();
    match crate::claude_desktop::uninstall_extension(namespace) {
        Ok(true) => 1,
        Ok(false) => 0,
        Err(crate::claude_desktop::InstallError::NoExtensionsRoot) => -1,
        Err(crate::claude_desktop::InstallError::BinaryMissing) => -2,
        Err(crate::claude_desktop::InstallError::CopyFailed(_)) => -3,
        Err(crate::claude_desktop::InstallError::WriteFailed(_)) => -4,
        Err(crate::claude_desktop::InstallError::ParseFailed(_)) => -5,
    }
}

// ── Notion integration ─────────────────────────────────────────────
// Internal-integration-token model: user pastes a `ntn_...` token
// from notion.so/my-integrations into the Settings UI; we store it
// in the AES-256 keystore alongside STT/LLM keys, then use it to
// send meeting recaps via the Notion REST API. See `notion.rs`.

/// Read an optional C string as an owned `String`; null or invalid UTF-8
/// becomes empty. The Confluence entries take several optional arguments
/// (the connect wizard supplies them, Settings lets them fall back to the
/// saved config), and this keeps that from being four nested matches.
fn cstr_or_empty(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .unwrap_or("")
        .to_string()
}

/// Store (or clear, with an empty string) the Confluence API token.
///
/// Mirror of `dimmy_notion_set_token`. The token is the only secret here:
/// site and email ride in config JSON because they are not.
///
/// # Safety
/// `token_ptr` must be a valid NUL-terminated UTF-8 string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_confluence_set_token(token_ptr: *const c_char) -> c_int {
    if token_ptr.is_null() {
        return -1;
    }
    let token = match unsafe { CStr::from_ptr(token_ptr) }.to_str() {
        Ok(s) => s,
        Err(_) => return -1,
    };
    let st = state();
    match save_key_with_store(&st.key_store, KeyringScope::ConfluenceToken, token, false) {
        Ok(_) => {
            log(&format!(
                "[Confluence] token {} ({} chars)",
                if token.is_empty() { "cleared" } else { "set" },
                token.len()
            ));
            0
        }
        Err(e) => {
            log(&format!("[Confluence] save_key failed: {}", e));
            -1
        }
    }
}

/// Returns 1 if a Confluence API token is stored, 0 otherwise.
#[no_mangle]
pub extern "C" fn dimmy_confluence_has_token() -> c_int {
    let st = state();
    match crate::load_key_with_store(&st.key_store, KeyringScope::ConfluenceToken, false) {
        Some(t) if !t.is_empty() => 1,
        _ => 0,
    }
}

/// Validate credentials. `{"ok":true,"site":"...","account":"..."}` on success.
///
/// Takes site + email as ARGUMENTS rather than reading config, because the
/// connect wizard tests before it saves: the point of the button is to find
/// out whether these values work, and persisting them first would leave a
/// broken configuration behind when they do not.
///
/// # Safety
/// Pointers must be valid NUL-terminated UTF-8; `out_buf` must hold `buf_len`.
#[no_mangle]
pub unsafe extern "C" fn dimmy_confluence_test_connection(
    site_ptr: *const c_char,
    email_ptr: *const c_char,
    token_ptr: *const c_char,
    out_buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    let site = cstr_or_empty(site_ptr);
    let email = cstr_or_empty(email_ptr);
    // An empty token argument means "use the one already saved": the wizard
    // sends it explicitly on first connect, Settings re-tests without it.
    let token = {
        let arg = cstr_or_empty(token_ptr);
        if arg.is_empty() {
            let st = state();
            crate::load_key_with_store(&st.key_store, KeyringScope::ConfluenceToken, false)
                .unwrap_or_default()
        } else {
            arg
        }
    };

    let rt = match tokio::runtime::Runtime::new() {
        Ok(r) => r,
        Err(_) => return -1,
    };
    let json = match rt.block_on(crate::confluence::ping(&site, &email, &token)) {
        Ok(info) => serde_json::json!({
            "ok": true,
            "site": info.site,
            "account": info.account_name,
        }),
        Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
    };
    write_to_buf(&json.to_string(), out_buf, buf_len)
}

/// Spaces the account can see, personal first. `{"ok":true,"spaces":[...]}`.
///
/// # Safety
/// Pointers must be valid NUL-terminated UTF-8; `out_buf` must hold `buf_len`.
#[no_mangle]
pub unsafe extern "C" fn dimmy_confluence_spaces(
    site_ptr: *const c_char,
    email_ptr: *const c_char,
    out_buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    let st = state();
    let site = {
        let arg = cstr_or_empty(site_ptr);
        if arg.is_empty() {
            st.confluence_site
                .lock()
                .map(|s| s.clone())
                .unwrap_or_default()
        } else {
            arg
        }
    };
    let email = {
        let arg = cstr_or_empty(email_ptr);
        if arg.is_empty() {
            st.confluence_email
                .lock()
                .map(|s| s.clone())
                .unwrap_or_default()
        } else {
            arg
        }
    };
    let token = crate::load_key_with_store(&st.key_store, KeyringScope::ConfluenceToken, false)
        .unwrap_or_default();

    let rt = match tokio::runtime::Runtime::new() {
        Ok(r) => r,
        Err(_) => return -1,
    };
    let json = match rt.block_on(crate::confluence::spaces(&site, &email, &token)) {
        Ok(list) => serde_json::json!({ "ok": true, "spaces": list }),
        Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
    };
    write_to_buf(&json.to_string(), out_buf, buf_len)
}

/// Send a meeting recap.md to the configured Confluence space.
///
/// Mirrors `dimmy_notion_send_recap` including the AI-Act step: the recap
/// goes through `recap_for_sharing` first, which drops Dimmy internal HTML
/// comments and puts a VISIBLE "generated with AI" notice at the top. That
/// matters more here than on Notion, not less: a corporate wiki page is read
/// by colleagues who were never in the room.
///
/// # Safety
/// Pointers must be valid NUL-terminated UTF-8; `out_buf` must hold `buf_len`.
#[no_mangle]
pub unsafe extern "C" fn dimmy_confluence_send_recap(
    meeting_dir_ptr: *const c_char,
    out_buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if meeting_dir_ptr.is_null() || out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    let dir_str = match unsafe { CStr::from_ptr(meeting_dir_ptr) }.to_str() {
        Ok(s) if !s.is_empty() => s,
        _ => return -1,
    };
    let dir = std::path::PathBuf::from(dir_str);
    let st = state();

    let token =
        match crate::load_key_with_store(&st.key_store, KeyringScope::ConfluenceToken, false) {
            Some(t) if !t.is_empty() => t,
            _ => {
                let json = r#"{"ok":false,"error":"Confluence API token not set"}"#;
                return write_to_buf(json, out_buf, buf_len);
            }
        };
    let get = |m: &Mutex<String>| m.lock().map(|s| s.clone()).unwrap_or_default();
    let site = get(&st.confluence_site);
    let email = get(&st.confluence_email);
    let space_id = get(&st.confluence_space_id);
    let parent_id = get(&st.confluence_parent_id);

    let recap_path = dir.join("recap.md");
    let markdown = match std::fs::read_to_string(&recap_path) {
        Ok(m) if !m.trim().is_empty() => m,
        Ok(_) => {
            let json = r#"{"ok":false,"error":"recap.md is empty"}"#;
            return write_to_buf(json, out_buf, buf_len);
        }
        Err(_) => {
            let json = r#"{"ok":false,"error":"recap.md not found in meeting dir"}"#;
            return write_to_buf(json, out_buf, buf_len);
        }
    };
    let lang = st
        .language
        .lock()
        .map(|l| l.clone())
        .unwrap_or_else(|_| "en".to_string());
    let markdown = crate::meeting::recap_for_sharing(&markdown, &lang);
    let title = crate::notion::meeting_dir_to_title(&dir, &markdown);

    let rt = match tokio::runtime::Runtime::new() {
        Ok(r) => r,
        Err(_) => return -1,
    };
    let json = match rt.block_on(crate::confluence::send_meeting_recap(
        &site, &email, &token, &space_id, &parent_id, &title, &markdown,
    )) {
        Ok(page) => {
            log(&format!(
                "[Confluence] recap sent for {} -> {}",
                dir.display(),
                page.url
            ));
            serde_json::json!({ "ok": true, "id": page.id, "url": page.url })
        }
        Err(e) => {
            log(&format!("[Confluence] recap send failed: {}", e));
            crate::telemetry::report(
                crate::telemetry::Subsystem::Integration,
                crate::telemetry::sanitize::error_category(&e.to_string(), None),
                "confluence",
                &e.to_string(),
            );
            serde_json::json!({ "ok": false, "error": e.to_string() })
        }
    };
    write_to_buf(&json.to_string(), out_buf, buf_len)
}

/// Set the Notion integration token. Empty token = clear (no upload
/// possible until re-set). Returns 0 on success, -1 on lock failure.
///
/// # Safety
/// `token_ptr` must be a valid null-terminated UTF-8 C string. NULL is
/// rejected (-1). Empty string clears the stored token.
#[no_mangle]
pub unsafe extern "C" fn dimmy_notion_set_token(token_ptr: *const c_char) -> c_int {
    if token_ptr.is_null() {
        return -1;
    }
    let token = match unsafe { CStr::from_ptr(token_ptr) }.to_str() {
        Ok(s) => s,
        Err(_) => return -1,
    };
    let st = state();
    let result = if token.is_empty() {
        save_key_with_store(&st.key_store, KeyringScope::NotionToken, "", false)
    } else {
        save_key_with_store(&st.key_store, KeyringScope::NotionToken, token, false)
    };
    match result {
        Ok(_) => {
            log(&format!(
                "[Notion] token {} ({} chars)",
                if token.is_empty() { "cleared" } else { "set" },
                token.len()
            ));
            0
        }
        Err(e) => {
            log(&format!("[Notion] save_key failed: {}", e));
            -1
        }
    }
}

/// Returns 1 if a Notion token is currently stored, 0 otherwise.
#[no_mangle]
pub extern "C" fn dimmy_notion_has_token() -> c_int {
    let st = state();
    let token = crate::load_key_with_store(
        &st.key_store,
        crate::provider::KeyringScope::NotionToken,
        false,
    );
    if token.as_deref().map(|s| !s.is_empty()).unwrap_or(false) {
        1
    } else {
        0
    }
}

/// Save an API key for a specific provider into a specific keystore
/// scope, WITHOUT changing the dictation `llm_api_url`. Used by the
/// Recap LLM Settings section to save a key for a vendor different
/// from the dictation provider, or a second key for the SAME vendor
/// (when the recap toggle "Use my saved <vendor> key" is OFF).
///
/// `scope_ptr` must be one of: "llm" (KeyringScope::Llm) or "recap"
/// (KeyringScope::Recap). Anything else is rejected.
/// `provider_ptr` must be a lowercase tag accepted by
/// `Provider::from_tag` AND have a `default_llm_url` mapping (so:
/// anthropic, openai, gemini, groq, openrouter, fireworks, together).
/// Local / Custom / Deepgram are rejected (no LLM completions
/// endpoint).
///
/// Returns:
///   0  = saved (or cleared)
///   -1 = invalid arg (NULL ptr, bad UTF-8, unknown scope, unknown / unmapped vendor)
///   -2 = keystore write failed
///
/// # Safety
/// All three pointers must be valid null-terminated UTF-8 C strings.
/// NULL is rejected (-1). Empty `key` clears the stored key for that
/// (scope, vendor) pair.
#[no_mangle]
pub unsafe extern "C" fn dimmy_save_llm_provider_key(
    scope_ptr: *const c_char,
    provider_ptr: *const c_char,
    key_ptr: *const c_char,
) -> c_int {
    if scope_ptr.is_null() || provider_ptr.is_null() || key_ptr.is_null() {
        return -1;
    }
    let scope_tag = match unsafe { CStr::from_ptr(scope_ptr) }.to_str() {
        Ok(s) => s,
        Err(_) => return -1,
    };
    let provider_tag = match unsafe { CStr::from_ptr(provider_ptr) }.to_str() {
        Ok(s) => s,
        Err(_) => return -1,
    };
    let key = match unsafe { CStr::from_ptr(key_ptr) }.to_str() {
        Ok(s) => s,
        Err(_) => return -1,
    };
    let provider = match Provider::from_tag(provider_tag) {
        Some(p) => p,
        None => {
            log(&format!(
                "[Keystore] rejecting save for unknown provider tag '{}'",
                provider_tag
            ));
            return -1;
        }
    };
    // Scope is validated against the provider's capabilities: "stt" only for
    // speech-capable vendors (Deepgram is STT-only and has no LLM URL, but is
    // valid here), "llm"/"recap" only for vendors with a completions endpoint.
    let scope = match scope_tag {
        "stt" if provider.supports_stt() => KeyringScope::Stt(provider),
        "llm" if provider.default_llm_url().is_some() => KeyringScope::Llm(provider),
        "recap" if provider.default_llm_url().is_some() => KeyringScope::Recap(provider),
        _ => {
            log(&format!(
                "[Keystore] rejecting scope '{}' for provider '{}' (capability mismatch)",
                scope_tag, provider_tag
            ));
            return -1;
        }
    };
    let st = state();
    let use_kr = st.use_keyring.lock().map(|k| *k).unwrap_or(false);
    match save_key_with_store(&st.key_store, scope, key, use_kr) {
        Ok(_) => {
            log(&format!(
                "[Keystore] {} key {} for provider={}",
                scope_tag,
                if key.is_empty() { "cleared" } else { "saved" },
                provider.as_str()
            ));
            0
        }
        Err(e) => {
            log(&format!(
                "[Keystore] save failed for scope={} provider={}: {}",
                scope_tag,
                provider.as_str(),
                e
            ));
            crate::telemetry::report(
                crate::telemetry::Subsystem::Keystore,
                "save_failed",
                provider.as_str(),
                &e.to_string(),
            );
            -2
        }
    }
}

/// Verify the stored Notion token by calling /v1/users/me. Writes a
/// JSON envelope to `out_buf`:
///   `{"ok":true,"bot_name":"Dimmy","workspace_name":"Konrad's Workspace"}`
/// or
///   `{"ok":false,"error":"Notion API 401: ..."}`
///
/// Returns the JSON length on success, -1 on invalid args / no token.
///
/// # Safety
/// `out_buf` must be a valid writable buffer of `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_notion_test_connection(
    out_buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    let st = state();
    let token = match crate::load_key_with_store(
        &st.key_store,
        crate::provider::KeyringScope::NotionToken,
        false,
    ) {
        Some(t) if !t.is_empty() => t,
        _ => {
            let json = r#"{"ok":false,"error":"Notion token not set"}"#;
            return write_to_buf(json, out_buf, buf_len);
        }
    };
    let rt = match tokio::runtime::Runtime::new() {
        Ok(r) => r,
        Err(_) => return -1,
    };
    let result = rt.block_on(crate::notion::ping(&token));
    let json = match result {
        Ok(info) => serde_json::json!({
            "ok": true,
            "bot_name": info.bot_name,
            "workspace_name": info.workspace_name,
        })
        .to_string(),
        Err(e) => serde_json::json!({
            "ok": false,
            "error": format!("{}", e),
        })
        .to_string(),
    };
    write_to_buf(&json, out_buf, buf_len)
}

/// Search Notion for pages + databases the integration has access to.
/// Used by the Settings picker. Writes JSON array:
///   `[{"id":"...","object":"page","title":"Notes","parent_label":"Workspace","url":"..."}, ...]`
/// Returns the JSON length on success, -1 on invalid args / no token,
/// or writes a `{"error":"..."}` envelope on API failure with length.
///
/// # Safety
/// `query_ptr` and `out_buf` must be valid C string / writable buffer.
#[no_mangle]
pub unsafe extern "C" fn dimmy_notion_search(
    query_ptr: *const c_char,
    out_buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    let query = if query_ptr.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(query_ptr) }
            .to_str()
            .unwrap_or("")
            .to_string()
    };
    let st = state();
    let token = match crate::load_key_with_store(
        &st.key_store,
        crate::provider::KeyringScope::NotionToken,
        false,
    ) {
        Some(t) if !t.is_empty() => t,
        _ => {
            let json = r#"{"error":"Notion token not set"}"#;
            return write_to_buf(json, out_buf, buf_len);
        }
    };
    let rt = match tokio::runtime::Runtime::new() {
        Ok(r) => r,
        Err(_) => return -1,
    };
    let result = rt.block_on(crate::notion::search(&token, &query));
    let json = match result {
        Ok(items) => serde_json::to_string(&items).unwrap_or_else(|_| "[]".to_string()),
        Err(e) => serde_json::json!({
            "error": format!("{}", e),
        })
        .to_string(),
    };
    write_to_buf(&json, out_buf, buf_len)
}

/// Send a meeting's recap to the configured Notion target. Reads
/// `recap.md` from the meeting dir; falls back to `transcripts.txt` +
/// regenerated recap if recap.md doesn't exist (caller's
/// responsibility to ensure recap was produced first).
///
/// Writes a JSON envelope to `out_buf`:
///   `{"ok":true,"page_id":"...","page_url":"https://www.notion.so/..."}`
/// or
///   `{"ok":false,"error":"..."}`
///
/// Returns the JSON length, or -1 on invalid args.
///
/// # Safety
/// `meeting_dir_ptr` and `out_buf` must be valid C string / writable
/// buffer.
#[no_mangle]
pub unsafe extern "C" fn dimmy_notion_send_recap(
    meeting_dir_ptr: *const c_char,
    out_buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if meeting_dir_ptr.is_null() || out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    let dir_str = match unsafe { CStr::from_ptr(meeting_dir_ptr) }.to_str() {
        Ok(s) if !s.is_empty() => s,
        _ => return -1,
    };
    let dir = std::path::PathBuf::from(dir_str);
    let st = state();

    let token = match crate::load_key_with_store(
        &st.key_store,
        crate::provider::KeyringScope::NotionToken,
        false,
    ) {
        Some(t) if !t.is_empty() => t,
        _ => {
            let json = r#"{"ok":false,"error":"Notion token not set"}"#;
            return write_to_buf(json, out_buf, buf_len);
        }
    };

    let target_id = st
        .notion_target_id
        .lock()
        .ok()
        .map(|s| s.clone())
        .unwrap_or_default();
    if target_id.is_empty() {
        let json = r#"{"ok":false,"error":"Notion target page not configured"}"#;
        return write_to_buf(json, out_buf, buf_len);
    }
    let target_kind = st
        .notion_target_kind
        .lock()
        .ok()
        .map(|s| s.clone())
        .unwrap_or_else(|| "page".to_string());
    let target_title = st
        .notion_target_title
        .lock()
        .ok()
        .map(|s| s.clone())
        .unwrap_or_default();
    let target = crate::notion::NotionTarget {
        id: target_id,
        kind: target_kind,
        title: target_title,
    };

    let recap_path = dir.join("recap.md");
    let markdown = match std::fs::read_to_string(&recap_path) {
        Ok(s) => s,
        Err(_) => {
            let json = r#"{"ok":false,"error":"recap.md not found in meeting dir"}"#;
            return write_to_buf(json, out_buf, buf_len);
        }
    };
    if markdown.trim().is_empty() {
        let json = r#"{"ok":false,"error":"recap.md is empty"}"#;
        return write_to_buf(json, out_buf, buf_len);
    }

    // Title: prefer transcripts.txt content for a hint of subject;
    // fall back to meta.json timestamp via meeting_dir_to_title.
    let transcript = std::fs::read_to_string(dir.join("transcripts.txt")).unwrap_or_default();
    let title = crate::notion::meeting_dir_to_title(&dir, &transcript);

    // A Notion page is the surface where a recap is most likely to be shared
    // onward, and Notion's markdown conversion eats HTML comments — so the
    // machine-readable marker would be lost exactly there. Swap it for the
    // visible notice (AI Act art. 50) and drop Dimmy's internal tags.
    let lang = state()
        .language
        .lock()
        .map(|l| l.clone())
        .unwrap_or_else(|_| "en".to_string());
    let markdown = crate::meeting::recap_for_sharing(&markdown, &lang);

    let rt = match tokio::runtime::Runtime::new() {
        Ok(r) => r,
        Err(_) => return -1,
    };
    let result = rt.block_on(crate::notion::send_meeting_recap(
        &token, &title, &markdown, &target,
    ));
    let json = match result {
        Ok(page) => {
            log(&format!(
                "[Notion] recap sent for {} → {}",
                dir.display(),
                page.url
            ));
            crate::meeting::record_notion_page(&dir, &page.id, &page.url);
            serde_json::json!({
                "ok": true,
                "page_id": page.id,
                "page_url": page.url,
            })
            .to_string()
        }
        Err(e) => {
            log(&format!("[Notion] send failed: {}", e));
            crate::telemetry::report(
                crate::telemetry::Subsystem::Integration,
                crate::telemetry::sanitize::error_category(&e.to_string(), None),
                "notion",
                &e.to_string(),
            );
            serde_json::json!({
                "ok": false,
                "error": format!("{}", e),
            })
            .to_string()
        }
    };
    write_to_buf(&json, out_buf, buf_len)
}

/// Parse a `recap_model_override` config value into (provider, model).
///
/// Accepted shapes:
/// - `"local:<filename.gguf>"` → (`"local"`, `<filename.gguf>`)
/// - `"cloud:<model-id>"`      → (`"cloud"`, `<model-id>`)
/// - non-empty bare string     → (`"cloud"`, `<string>`)
///   Legacy path: every override written before the local-recap
///   feature was a cloud model id, so we keep that semantic.
/// - empty                     → (`""`, `""`)
///   Caller falls back to `llm_mode` + the configured dictation
///   `api_model` / `local_llm_model`.
///
/// Extracted so the routing logic gets unit-tested without standing
/// up the full FFI state machine.
pub(crate) fn parse_recap_override(input: &str) -> (&'static str, String) {
    if let Some(rest) = input.strip_prefix("local:") {
        ("local", rest.to_string())
    } else if let Some(rest) = input.strip_prefix("cloud:") {
        ("cloud", rest.to_string())
    } else if !input.is_empty() {
        ("cloud", input.to_string())
    } else {
        ("", String::new())
    }
}

/// Raw LLM call: send `prompt` to the configured LLM endpoint without
/// the dictation rewrite wrapper. Used by meeting-mode post-process
/// (recap + actions extraction) and any other caller that owns its
/// own prompt template.
///
/// `model_override` accepts the prefix-encoded shapes parsed by
/// [`parse_recap_override`]: bare cloud model id (legacy), `cloud:<id>`,
/// `local:<filename.gguf>`, or empty to fall back to llm_mode +
/// `api_model` / `local_llm_model`. Empty string is also accepted.
///
/// Returns the response byte length on success. Negative on error:
/// - -1 invalid args (null pointers, empty prompt)
/// - -2 no LLM API key / URL configured
/// - -3 generic HTTP / parsing error (back-compat — kept for
///   callers that just check `< 0`)
/// - -4 llm_mode=local (or `local:` prefix) but the requested Gemma
///   `.gguf` isn't on disk — caller surfaces "download from
///   Settings → LLM"
/// - -5 404 model-not-supported — the requested recap model is not
///   known to the configured provider URL. UI surfaces "Recap
///   model X is not supported by the configured provider. Settings
///   → Recap to fix." Most common when recap_model_override is a
///   Gemini / OpenAI model but the URL is Anthropic.
/// - -6 401 / 403 auth — invalid or missing API key for the
///   effective recap provider.
/// - -7 429 rate-limit — too many calls, retry later.
/// - -8 network / DNS / TLS — couldn't reach the endpoint.
/// - -12 local model could not be loaded or run because the GPU had
///   no room. The file IS on disk (that is -4) — what failed is the
///   allocation. Remedy: free VRAM or pick a smaller model.
/// - -13 local model failed for some other reason — see dimmy.log.
///
/// # Safety
/// `prompt_ptr` must be a valid null-terminated UTF-8 C string.
/// `model_override_ptr` is allowed to be null (treated as empty); when
/// non-null it must also be a valid null-terminated UTF-8 C string.
/// `out_buf` must be a valid writable buffer of at least `buf_len`
/// bytes. The caller must not free any of the pointers while the FFI
/// call is in flight.
#[no_mangle]
pub unsafe extern "C" fn dimmy_llm_call_raw(
    prompt_ptr: *const c_char,
    model_override_ptr: *const c_char,
    max_tokens: i32,
    out_buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    // -1 and -3 are bugs, not setup: they are reported here because the
    // host's `meeting.recap_completed` is no longer mirrored to Sentry.
    if prompt_ptr.is_null() || out_buf.is_null() || buf_len <= 0 {
        crate::telemetry::report(crate::telemetry::Subsystem::Recap, "invalid_args", "", "");
        return -1;
    }
    let prompt = match CStr::from_ptr(prompt_ptr).to_str() {
        Ok(s) if !s.is_empty() => s.to_string(),
        _ => {
            crate::telemetry::report(crate::telemetry::Subsystem::Recap, "invalid_args", "", "");
            return -1;
        }
    };
    let _purpose = crate::llm::StreamPurpose::Recap.mark();
    let model_override = if model_override_ptr.is_null() {
        String::new()
    } else {
        CStr::from_ptr(model_override_ptr)
            .to_str()
            .map(|s| s.to_string())
            .unwrap_or_default()
    };

    let st = state();
    let api_url = st.llm_api_url.lock().map(|u| u.clone()).unwrap_or_default();
    let api_model = st
        .llm_api_model
        .lock()
        .map(|m| m.clone())
        .unwrap_or_default();
    let api_key = st
        .llm_api_key
        .lock()
        .ok()
        .and_then(|k| k.clone())
        .unwrap_or_default();
    // The recap-specific override wins. Empty string = "inherit"
    // (fall through to the dictation knob). Lets a user run fast
    // dictation via API key while routing the meeting recap via
    // subscription to avoid spending Opus credit.
    // Recap auth is independent of the dictation `llm_auth_method`.
    // The Settings UI exposes a dedicated toggle ("Use Anthropic
    // subscription for recap"); when off, the field is empty here and
    // we default to `api_key` — NEVER inherit `subscription` from the
    // dictation knob. Reason: a user can run dictation via subscription
    // (Anthropic Claude) and recap via Gemini API key — those two
    // paths are orthogonal. The previous inherit semantics routed the
    // Gemini recap through `claude` CLI, which doesn't know the model
    // and exits non-zero ("HTTP 1" surfaced in dimmy.log 2026-05-16).
    let recap_override = st
        .recap_auth_method
        .lock()
        .map(|s| s.clone())
        .unwrap_or_default();
    let mut auth_method = if recap_override.is_empty() {
        "api_key".to_string()
    } else {
        recap_override
    };

    // ── Routing: explicit recap-model override > llm_mode default ─
    //
    // `model_override` (recap_model_override in config) accepts three
    // shapes, parsed here so the UI can offer a single picker spanning
    // local + cloud:
    //   - `local:<filename.gguf>`   → force local Gemma, this filename
    //   - `cloud:<model-id>`        → force cloud, this model
    //   - bare string (no `:` prefix) or empty → legacy: fall back to
    //     llm_mode + (api_model | local_llm_model)
    //
    // Why: lets the user keep llm_mode=local for fast/private dictation
    // AND pick Opus 4.7 (or Gemini 2.5) for the meeting recap, OR vice
    // versa (cloud dictation + local Gemma recap). Backward-compat:
    // existing recap_model_override values without a colon prefix are
    // treated as cloud model names, preserving current behaviour.
    let llm_mode = st
        .llm_mode
        .lock()
        .map(|m| m.clone())
        .unwrap_or_else(|_| "cloud".to_string());
    let (forced_provider, parsed_model) = parse_recap_override(&model_override);
    let effective_mode = match forced_provider {
        "local" => "local",
        "cloud" => "cloud",
        _ => llm_mode.as_str(),
    };

    if effective_mode == "local" {
        let model_filename = if !parsed_model.is_empty() && forced_provider == "local" {
            parsed_model.clone()
        } else {
            st.local_llm_model
                .lock()
                .map(|m| m.clone())
                .unwrap_or_else(|_| crate::local_llm::DEFAULT_LLM_MODEL.to_string())
        };
        let model_path = crate::local_llm::model_path(&model_filename);
        if !model_path.is_file() {
            log(&format!(
                "[LlmRaw] local mode but model not on disk: {} — download from Settings → LLM",
                model_path.display()
            ));
            return -4;
        }
        let max_tokens_local = if max_tokens <= 0 {
            4096_u32
        } else {
            (max_tokens as u32).min(4096)
        };
        log(&format!(
            "[LlmRaw] local recap → {} ({} max tokens)",
            model_filename, max_tokens_local
        ));
        return match crate::local_llm::process_raw_prompt_local(
            &model_path,
            &prompt,
            max_tokens_local,
        ) {
            Ok(text) => {
                log(&format!(
                    "[LlmRaw] local ok — {} chars (model={})",
                    text.len(),
                    model_filename
                ));
                write_to_buf(&text, out_buf, buf_len)
            }
            Err(e) => {
                let msg = format!("{}", e);
                log(&format!(
                    "[LlmRaw] local failed: {}",
                    crate::truncate_utf8(&msg, 200)
                ));
                crate::telemetry::report(
                    crate::telemetry::Subsystem::Recap,
                    "local_failed",
                    "local",
                    &msg,
                );
                local_failure_rc(&msg)
            }
        };
    }

    // ── Cloud branch ─────────────────────────────────────────────
    // Recap vendor is DERIVED from the parsed model id (no separate
    // provider config field — single picker UI). Key resolution:
    //
    //   1. model empty / unknown vendor → inherit dictation URL+key
    //   2. model vendor == dictation vendor:
    //        - `recap_use_same_key` ON  → reuse dictation key
    //        - `recap_use_same_key` OFF → load `Recap(vendor)` key
    //   3. model vendor != dictation vendor:
    //        - `recap_use_same_key` ON  → try `Llm(vendor)`, fall
    //          back to `Stt(vendor)` (cross-layer skip — user's STT
    //          may share a vendor with the recap even if the LLM
    //          sits on a different one)
    //        - `recap_use_same_key` OFF → load `Recap(vendor)` key
    //
    // Subscription mode (Claude Code CLI) needs no api_url/api_key —
    // the local `claude` binary handles both. Legacy `claude-code://`
    // URL also counts as a "no key needed" signal for back-compat.
    let dictation_vendor = Provider::from_url(&api_url);
    let recap_vendor_derived = if parsed_model.is_empty() {
        None
    } else {
        // Prefix match first (covers claude-*/gpt-*/gemini-* incl. ids we
        // don't ship), then the catalog for every other vendor — without
        // that second step a Together/Groq recap model resolves to None
        // and inherits the DICTATION endpoint, which 404s on a model id
        // it has never heard of.
        Provider::from_model_id(&parsed_model)
            .or_else(|| Provider::from_catalog_model_id(&parsed_model))
            .filter(|v| v.default_llm_url().is_some())
    };
    let use_kr = st.use_keyring.lock().map(|k| *k).unwrap_or(false);
    let recap_same_key = st.recap_use_same_key.lock().map(|b| *b).unwrap_or(true);
    let (effective_url, effective_key) = match recap_vendor_derived {
        None => {
            // "Pick best" / no explicit recap model → inherit the dictation
            // provider URL + key. The in-memory dictation key can be empty
            // even when the provider IS configured: the key is saved to the
            // keystore by the Providers page, but the in-memory llm_api_key
            // slot only gets populated when a dictation LLM rewrite runs. A
            // user who never triggers dictation rewrite (or uses a different
            // STT vendor) hits an empty in-memory key here and the recap
            // dies with -2 "configure a key" despite a perfectly good saved
            // key. Fall back to the keystore for the dictation vendor (Llm
            // scope, then Stt) so Pick-best recap authenticates like every
            // other branch already does. Burned 2026-06-02: Groq LLM +
            // Pick-best recap returned -2 with a saved Groq key.
            let key = if !api_key.is_empty() {
                api_key.clone()
            } else {
                crate::load_key_with_store(
                    &st.key_store,
                    crate::provider::KeyringScope::Llm(dictation_vendor),
                    use_kr,
                )
                .filter(|k| !k.is_empty())
                .or_else(|| {
                    crate::load_key_with_store(
                        &st.key_store,
                        crate::provider::KeyringScope::Stt(dictation_vendor),
                        use_kr,
                    )
                })
                .unwrap_or_default()
            };
            log(&format!(
                "[LlmRaw] recap pick-best (inherit {}) — in_mem_key={} resolved_key={}",
                dictation_vendor.as_str(),
                !api_key.is_empty(),
                !key.is_empty()
            ));
            (api_url.clone(), key)
        }
        Some(vendor) if vendor == dictation_vendor => {
            // Same vendor as dictation. Toggle picks: reuse dictation
            // key (default) or load a dedicated `Recap(vendor)` key.
            let url = api_url.clone();
            let key = if recap_same_key {
                api_key.clone()
            } else {
                crate::load_key_with_store(
                    &st.key_store,
                    crate::provider::KeyringScope::Recap(vendor),
                    use_kr,
                )
                .unwrap_or_default()
            };
            log(&format!(
                "[LlmRaw] recap same-vendor ({}) — same_key={} key_present={}",
                vendor.as_str(),
                recap_same_key,
                !key.is_empty()
            ));
            (url, key)
        }
        Some(vendor) => {
            // Different vendor from dictation. Derive URL; key comes
            // from `Recap(vendor)` if same_key is OFF; else fall back
            // to upstream-saved keys (LLM scope first, STT scope second).
            let derived_url = vendor.default_llm_url().unwrap_or("").to_string();
            let key = if recap_same_key {
                let llm_key = crate::load_key_with_store(
                    &st.key_store,
                    crate::provider::KeyringScope::Llm(vendor),
                    use_kr,
                )
                .unwrap_or_default();
                if !llm_key.is_empty() {
                    llm_key
                } else {
                    // Cross-layer skip: STT scope may have it. Useful
                    // when the user runs e.g. Anthropic STT + OpenAI
                    // LLM + Anthropic recap and wants to reuse the
                    // already-saved Anthropic STT key.
                    crate::load_key_with_store(
                        &st.key_store,
                        crate::provider::KeyringScope::Stt(vendor),
                        use_kr,
                    )
                    .unwrap_or_default()
                }
            } else {
                crate::load_key_with_store(
                    &st.key_store,
                    crate::provider::KeyringScope::Recap(vendor),
                    use_kr,
                )
                .unwrap_or_default()
            };
            log(&format!(
                "[LlmRaw] recap cross-vendor ({}) — same_key={} url={} key_present={}",
                vendor.as_str(),
                recap_same_key,
                derived_url,
                !key.is_empty()
            ));
            (derived_url, key)
        }
    };
    // Defensive guard: subscription path goes through the local
    // `claude` CLI which only knows Claude-family models. If the
    // recap model is Gemini / OpenAI / Groq, fall back to the api_key
    // HTTP path (so the user gets the recap they configured) and log
    // a single, actionable warning instead of letting the CLI exit 1
    // and surface the cryptic "HTTP 1" error to the user.
    if auth_method == "subscription" {
        let model_is_claude = Provider::from_model_id(&parsed_model)
            .map(|v| v.is_anthropic())
            .unwrap_or(false);
        // OpenAI + subscription routes through the Codex CLI (ChatGPT
        // plan), Kimi + subscription through the Kimi CLI, so a non-Claude
        // model from either vendor is fine — don't fall back.
        let url_is_openai = Provider::from_url(&effective_url).is_openai();
        let url_is_kimi = Provider::from_url(&effective_url).is_kimi();
        if !model_is_claude && !url_is_openai && !url_is_kimi {
            log(&format!(
                "[LlmRaw] subscription requested but model '{}' is neither Claude- nor \
                 OpenAI-family — falling back to api_key path (subscription routes only to \
                 the `claude` or `codex` CLI)",
                parsed_model
            ));
            auth_method = "api_key".to_string();
        }
    }
    let is_subscription = auth_method == "subscription"
        || crate::claude_code::is_claude_code_url(&effective_url)
        || crate::codex::is_codex_url(&effective_url)
        || crate::kimi_cli::is_kimi_cli_url(&effective_url);
    if !is_subscription && (effective_url.is_empty() || effective_key.is_empty()) {
        log(&format!(
            "[LlmRaw] missing recap URL or key (effective_url={}, key_present={})",
            if effective_url.is_empty() {
                "<empty>"
            } else {
                "<set>"
            },
            !effective_key.is_empty(),
        ));
        return -2;
    }
    // Model: prefix-stripped override, OR legacy bare override, OR api_model.
    let model = if !parsed_model.is_empty() {
        parsed_model
    } else {
        api_model
    };
    if model.is_empty() {
        log("[LlmRaw] no model — neither api_model nor override provided");
        return -2;
    }
    let max_tokens_u = if max_tokens <= 0 {
        4096
    } else {
        max_tokens as u64
    };

    let runtime = match tokio::runtime::Runtime::new() {
        Ok(r) => r,
        Err(e) => {
            log(&format!("[LlmRaw] tokio runtime: {}", e));
            crate::telemetry::report(
                crate::telemetry::Subsystem::Recap,
                "runtime",
                "",
                &e.to_string(),
            );
            return -3;
        }
    };
    log(&format!(
        "[LlmRaw] dispatch url={} model={} auth={}",
        effective_url, model, auth_method,
    ));
    let result = runtime.block_on(async {
        crate::llm::process_raw_prompt(
            &effective_url,
            &model,
            &effective_key,
            &prompt,
            max_tokens_u,
            &auth_method,
        )
        .await
    });
    match result {
        Ok(text) => {
            log(&format!(
                "[LlmRaw] ok — {} chars in (model={})",
                text.len(),
                model
            ));
            write_to_buf(&text, out_buf, buf_len)
        }
        Err(e) => {
            // SECURITY: Display strips the body so the Sentry / event
            // path never leaks the prompt. The full body still lands
            // in dimmy.log for local debugging via the explicit log
            // call below.
            let display_short = format!("{}", e);
            log(&format!(
                "[LlmRaw] failed: {}",
                crate::truncate_utf8(&display_short, 200)
            ));

            // Report it. Until now this branch returned an rc and told
            // NOBODY: no Sentry, no PostHog, and `meeting.recap_completed`
            // carried only `success: false`. 21 of 57 recaps failed over
            // 60 days (2026-09-03) and not one of them is diagnosable,
            // while the user sat in front of a recap that never arrived.
            // Same shape as the dictation LLM path so both read alike.
            let provider_static: &'static str =
                crate::telemetry::sanitize::provider_from_url(&effective_url);
            let category =
                crate::telemetry::sanitize::error_category(&display_short, llm_http_status(&e));
            crate::telemetry::report(
                crate::telemetry::Subsystem::Recap,
                llm_report_kind(&e, category),
                provider_static,
                &display_short,
            );
            emit_event(
                "error",
                &error_event_payload("recap", &display_short, provider_static, category),
            );

            // Categorize the error so the UI can render a specific,
            // actionable message instead of a generic "failed". The
            // body INSPECTION here is INTERNAL only — only the
            // categorical &'static str escapes via the return code,
            // never the body text itself.
            categorize_llm_error_to_rc(&e)
        }
    }
}

/// Map an LlmError into the dimmy_llm_call_raw return code so the
/// UI can show a categorical, actionable message without ever
/// seeing the response body (which would contain the user's prompt
/// echoed back by the provider — a transcript leak risk).
///
/// Return-code contract (documented also in `dimmy_llm_call_raw`'s
/// rustdoc — keep in sync):
/// - -3 generic HTTP / parse error (kept for back-compat)
/// - -5 404 model-not-supported — the requested model id is not
///   known to the configured provider URL. Most common cause:
///   user picked a Gemini / OpenAI model as recap_model_override
///   but the recap dispatch URL is `api.anthropic.com`. UI
///   should point at Settings → Recap to fix.
/// - -6 401 / 403 auth — invalid or missing API key for the
///   effective recap provider.
/// - -7 429 rate-limit — too many calls, retry later.
/// - -8 network / DNS — couldn't reach the endpoint.
/// - -9 413 payload too large — the recap prompt exceeds the model's
///   context window or the plan's per-request / per-minute token limit
///   (common on Groq free tier). UI should suggest a larger-context
///   model or a higher-tier provider.
/// - -10 truncated — the output hit the token limit even after the 4x
///   headroom retry. UI should suggest a larger-context model or a
///   shorter input; the partial answer is never returned.
/// - -11 refusal — the model declined on safety grounds (Fable 5+
///   stop_reason=refusal). UI should suggest rewording; retrying
///   unchanged input cannot succeed.
pub(crate) fn categorize_llm_error_to_rc(err: &crate::error::LlmError) -> c_int {
    use crate::error::LlmError;
    match err {
        LlmError::Api { status, body } => {
            match *status {
                401 | 403 => -6,
                429 => -7,
                413 => -9, // payload / context / tokens-per-minute too large
                404 => {
                    // Model-not-found is the specific case we care
                    // about most. Anthropic 404 bodies contain
                    // `"type":"not_found_error"` + `"model:"`; OpenAI
                    // returns `"model_not_found"` in the error code
                    // field; Google returns `"NOT_FOUND"` and lists
                    // the bad model. All three include the substring
                    // "model" in the JSON body. False positives are
                    // unlikely because a generic 404 has no "model"
                    // mention.
                    let lower = body.to_ascii_lowercase();
                    if lower.contains("model") {
                        -5
                    } else {
                        -3
                    }
                }
                s if (500..600).contains(&s) => -3, // 5xx server — generic for now
                _ => -3,
            }
        }
        LlmError::Network(_) => -8,
        LlmError::NoApiKey(_) => -6, // user-visible as "key issue"
        LlmError::LocalModel(_) => -4,
        // ADDITIVE codes (2026-07-05) — the -1..-9 table is contractual
        // and unchanged; hosts that predate these fall through to their
        // generic default message.
        // Token-limit truncation that survived the 4x headroom retry:
        // the answer would be incomplete — the remedy is a smaller
        // input or a larger-context model, NOT a retry-as-is.
        LlmError::Truncated => -10,
        // Safety refusal (Fable 5+): rewording the input is the only
        // remedy — very different advice from a generic HTTP failure.
        LlmError::Refusal => -11,
    }
}

/// Which return code a LOCAL LLM failure deserves.
///
/// The local branch used to return -3 for everything, and -3 is the
/// host's "LLM HTTP call failed — provider returned an unexpected
/// error". So a model that did not fit in VRAM was reported as a cloud
/// provider problem, and the user went looking at their network and
/// their API key. Seen 2026-09-06: Qwen 3 4B (2330 MB) against 2132 MB
/// free on a 4 GB card, while the Windows desktop held the rest.
///
/// llama.cpp does not give us a typed out-of-memory error — the ggml
/// "failed to allocate VulkanN buffer" line goes to the log hook, and
/// what reaches us is a load or context-creation failure. Those two
/// are overwhelmingly memory on a machine that has the file on disk,
/// which is why they map to -12; anything else stays generic.
fn local_failure_rc(msg: &str) -> c_int {
    let m = msg.to_ascii_lowercase();
    if m.contains("allocate")
        || m.contains("load llm model")
        || m.contains("context creation failed")
    {
        -12
    } else {
        -13
    }
}

/// `dimmy-setup` in-process: the Windows/Linux launcher and the macOS app's
/// `--setup` mode both call this with their own argv (program name
/// excluded). Prints JSON on stdout and returns the process exit code: 0 ok,
/// 1 failed, 2 bad usage or invalid settings, 3 Dimmy is running and the
/// command would write. Never call `dimmy_init` in the same process first:
/// the CLI builds its own headless state.
///
/// # Safety
/// `argv` must point to `argc` valid NUL-terminated UTF-8 C strings.
#[no_mangle]
pub unsafe extern "C" fn dimmy_setup_cli(argc: c_int, argv: *const *const c_char) -> c_int {
    use std::io::Write;
    assert!(argc >= 0, "dimmy_setup_cli: negative argc");
    assert!(
        argc == 0 || !argv.is_null(),
        "dimmy_setup_cli: null argv with argc > 0"
    );
    crate::telemetry::set_enabled(false);
    crate::telemetry::set_crash_enabled(false);
    crate::set_log_to_stderr(false);
    let mut args: Vec<String> = Vec::with_capacity(argc as usize);
    for i in 0..argc as usize {
        let p = *argv.add(i);
        assert!(!p.is_null(), "dimmy_setup_cli: null argument {i}");
        match CStr::from_ptr(p).to_str() {
            Ok(s) => args.push(s.to_string()),
            Err(_) => {
                let v = serde_json::json!({ "ok": false, "error": {
                    "code": "usage", "message": "arguments must be UTF-8", "fix": "" } });
                let _ = writeln!(std::io::stdout(), "{v}");
                return crate::setup_cli::EXIT_USAGE;
            }
        }
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crate::setup_cli::run(&args, &mut std::io::stdout())
    }));
    match result {
        Ok(code) => {
            assert!((0..=3).contains(&code), "exit code out of contract: {code}");
            code
        }
        Err(_) => {
            let v = serde_json::json!({ "ok": false, "error": {
                "code": "internal", "message": "dimmy-setup hit an internal error",
                "fix": "Run `dimmy-setup diag` and report it." } });
            let _ = writeln!(std::io::stdout(), "{v}");
            crate::setup_cli::EXIT_FAILED
        }
    }
}

/// Build flavor — "" (prod) or "staging". Embedded at compile time via
/// the `DIMMY_BUILD_FLAVOR` env var (build.rs). Native UIs read this on
/// launch and surface a "STAGING" watermark so a side-by-side tester
/// always knows which flavor they're looking at. Returns bytes written,
/// or -1 on null buffer.
#[no_mangle]
pub extern "C" fn dimmy_build_flavor(out_buf: *mut c_char, buf_len: c_int) -> c_int {
    write_to_buf(crate::build_flavor(), out_buf, buf_len)
}

/// Record the terms version the user accepted. An acceptance is a fact, not a
/// preference: an empty string (a host that has not loaded its settings yet)
/// and an oversized one are ignored, so nothing but a real version tag can
/// replace it and a stray save can never un-accept.
fn apply_terms_accepted_version(st: &AppState, version: &str) {
    let version = version.trim();
    if version.is_empty() || version.len() > 64 {
        return;
    }
    if let Ok(mut slot) = st.terms_accepted_version.lock() {
        *slot = version.to_string();
    }
    log(&format!("[Config] terms_accepted_version set to {version}"));
}

/// Same contract as `dimmy_model_catalog_json`: returns the TOTAL byte length
/// of `text` whatever `buf_len` is, and writes only when the buffer is usable.
/// A host calls once with `out_buf = null` to size, then again to read.
fn write_static_text(text: &str, out_buf: *mut c_char, buf_len: c_int) -> c_int {
    assert!(!text.is_empty(), "embedded legal text must not be empty");
    assert!(
        text.len() <= c_int::MAX as usize,
        "embedded legal text exceeds the c_int length contract"
    );
    if !out_buf.is_null() && buf_len > 0 {
        write_to_buf(text, out_buf, buf_len);
    }
    text.len() as c_int
}

/// The GNU AGPL v3 text. Length-query contract, see [`write_static_text`].
#[no_mangle]
pub extern "C" fn dimmy_license_text(out_buf: *mut c_char, buf_len: c_int) -> c_int {
    write_static_text(crate::LICENSE_TEXT, out_buf, buf_len)
}

/// Open source notices for the components Dimmy ships with. Length-query
/// contract, see [`write_static_text`].
#[no_mangle]
pub extern "C" fn dimmy_third_party_notices(out_buf: *mut c_char, buf_len: c_int) -> c_int {
    write_static_text(crate::THIRD_PARTY_NOTICES, out_buf, buf_len)
}

/// The licence (`kind` 0) or the open source notices (`kind` 1) as JSON
/// blocks to draw natively: `[{"t":"heading","level":1,"text":..},
/// {"t":"paragraph","text":..}, {"t":"table","header":[..],"rows":[[..]]},
/// {"t":"code","text":..}]`. Length-query contract, see
/// [`write_static_text`]; -1 for an unknown kind.
#[no_mangle]
pub extern "C" fn dimmy_legal_document(kind: c_int, out_buf: *mut c_char, buf_len: c_int) -> c_int {
    match kind {
        0 => write_static_text(crate::legal_doc::json(false), out_buf, buf_len),
        1 => write_static_text(crate::legal_doc::json(true), out_buf, buf_len),
        _ => -1,
    }
}

/// Version of the Terms of Service / EULA the app asks the user to accept.
/// Hosts store it in `terms_accepted_version` when the user ticks the box.
/// Returns bytes written, or -1 on a null buffer.
#[no_mangle]
pub extern "C" fn dimmy_terms_version(out_buf: *mut c_char, buf_len: c_int) -> c_int {
    write_to_buf(crate::TERMS_VERSION, out_buf, buf_len)
}

/// Recording-consent notice text (see [`crate::consent`]). `kind` = "modal"
/// (the confirmation shown to the recorder before a meeting starts) or
/// "announcement" (spoken via the host TTS + pasted into the call chat for the
/// participants). `lang` is a BCP-47-ish tag; unsupported tags fall back to
/// English. The announcement's storage clause is made accurate to the current
/// config: it says the recording stays on-device unless STT or LLM is cloud,
/// in which case it discloses external processing. Returns bytes written, -1
/// on bad args.
///
/// # Safety
/// `kind_ptr` and `lang_ptr` must be valid null-terminated UTF-8 C strings;
/// `out_buf` must be writable for `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_consent_text(
    kind_ptr: *const c_char,
    lang_ptr: *const c_char,
    out_buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if kind_ptr.is_null() || lang_ptr.is_null() {
        return -1;
    }
    let kind = match CStr::from_ptr(kind_ptr).to_str() {
        Ok(s) => s,
        Err(_) => return -1,
    };
    let lang = CStr::from_ptr(lang_ptr).to_str().unwrap_or("en");
    let text = match kind {
        "modal" => crate::consent::modal_text(lang),
        "announcement" => crate::consent::announcement_text(lang, consent_cloud_processing()),
        // Localized dialog chrome: "title" | "intro" | "confirm" | "cancel".
        other => match crate::consent::ui_text(other, lang) {
            Some(s) => s,
            None => return -1,
        },
    };
    write_to_buf(&text, out_buf, buf_len)
}

/// Which language is SPOKEN in `path_ptr` (an audio file), as its English
/// name ("Italian") ready to drop into a prompt. Writes 0 bytes when we
/// cannot say — see below.
///
/// The recap needs the language by NAME: told "answer in the transcript's
/// language" a 4 B local model answers in English on an Italian meeting
/// (measured 2026-09-07), and told "answer in Italian" it does not. The
/// settings combo cannot supply that name — it says which language the user
/// speaks, not which language this meeting was held in, and nobody changes it
/// before a call with a foreign client.
///
/// Deliberately advisory. An empty result is the normal answer whenever the
/// detection model is absent, the file will not decode, it is too short, or
/// the sampled windows disagree; the host then keeps the wording it already
/// uses. Nothing in the recap may depend on this succeeding.
///
/// Costs ~1.4 s: `ggml-tiny-q8_0` over five 30 s windows, which agreed with
/// `large-v3-turbo` on every one of ten real meetings.
///
/// Returns bytes written (0 = undecided), or -1 on bad arguments.
///
/// # Safety
/// `path_ptr` must be a valid null-terminated UTF-8 C string; `out_buf` must
/// point to at least `buf_len` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_detect_audio_language(
    path_ptr: *const c_char,
    out_buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if path_ptr.is_null() || out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    let Ok(path) = CStr::from_ptr(path_ptr).to_str() else {
        return -1;
    };
    if path.is_empty() {
        return -1;
    }
    // The English NAME, not the ISO code: the only consumer is the recap
    // prompt, and `llm::lang_name` is where that table already lives.
    // Returning the code would mean a copy of that table in the C# host and
    // another in the Swift one, which is how the two drift apart.
    let name = crate::lang_detect::detect_from_audio_file(std::path::Path::new(path))
        .map(|code| crate::llm::lang_name(&code))
        // `lang_name` answers "the requested language" for anything it does
        // not know — fine inside a translate instruction, useless in "write
        // your entire answer in ...". Unmapped means undetected.
        .filter(|name| *name != "the requested language")
        .unwrap_or("");
    write_to_buf(name, out_buf, buf_len)
}

/// Localized AI-Act art. 50(5) notice shown above a recap in the UI.
/// `kind` is "title" or "hint". Returns the byte length written, -1 on bad
/// args or an unknown kind.
///
/// True when the audio or transcript leaves the device: STT or LLM is cloud,
/// or the recap runs on a cloud model / subscription (see
/// [`crate::consent::cloud_processing`]). The announcement must disclose it,
/// so both the text and the recording ask the same question here rather than
/// each deciding for itself.
fn consent_cloud_processing() -> bool {
    let st = state();
    let read = |m: &Mutex<String>| m.lock().map(|s| s.clone()).unwrap_or_default();
    crate::consent::cloud_processing(
        &read(&st.stt_mode),
        &read(&st.llm_mode),
        &read(&st.recap_model_override),
        &read(&st.recap_auth_method),
    )
}

/// The participant announcement for THIS meeting: picks one of the wordings
/// (see [`crate::consent::ANNOUNCEMENT_VARIANTS`]) so the notice does not
/// repeat itself verbatim every day, writes the chosen index to
/// `out_variant`, and returns the text to paste into the chat.
///
/// The host must pass that same index to [`dimmy_consent_audio`]: the spoken
/// take and the pasted text are the same notice and may never disagree.
/// Returns bytes written, -1 on bad args.
///
/// # Safety
/// `lang_ptr` must be a valid null-terminated UTF-8 C string; `out_variant`
/// must be writable; `out_buf` must be writable for `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_consent_announcement(
    lang_ptr: *const c_char,
    out_variant: *mut c_int,
    out_buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if lang_ptr.is_null() || out_variant.is_null() {
        return -1;
    }
    let lang = CStr::from_ptr(lang_ptr).to_str().unwrap_or("en");
    let variant = crate::consent::next_announcement_variant();
    assert!(variant < crate::consent::ANNOUNCEMENT_VARIANTS);
    *out_variant = variant as c_int;
    let text = crate::consent::announcement_variant(lang, consent_cloud_processing(), variant);
    write_to_buf(&text, out_buf, buf_len)
}

/// The recorded take matching `dimmy_consent_announcement`'s variant, as MP3
/// bytes. The pointer is into the library's own read-only data and must NOT
/// be freed; it stays valid for the process lifetime. Writes the length to
/// `out_len`. Returns null on bad args.
///
/// # Safety
/// `lang_ptr` must be a valid null-terminated UTF-8 C string; `out_len` must
/// be writable.
#[no_mangle]
pub unsafe extern "C" fn dimmy_consent_audio(
    lang_ptr: *const c_char,
    variant: c_int,
    out_len: *mut c_int,
) -> *const u8 {
    if lang_ptr.is_null() || out_len.is_null() || variant < 0 {
        return std::ptr::null();
    }
    let lang = CStr::from_ptr(lang_ptr).to_str().unwrap_or("en");
    let audio =
        crate::consent::announcement_audio(lang, consent_cloud_processing(), variant as usize);
    assert!(!audio.is_empty(), "embedded consent take must not be empty");
    *out_len = audio.len() as c_int;
    audio.as_ptr()
}

/// 1 when the spoken notice must stay silent (see
/// [`crate::consent::announcement_audio_muted`]), 0 otherwise. The host
/// checks it before playing anything, the system-voice fallback included,
/// and logs "announce_muted" instead of "notice_played_locally".
#[no_mangle]
pub extern "C" fn dimmy_consent_audio_muted() -> c_int {
    crate::consent::announcement_audio_muted() as c_int
}

/// Separate from `dimmy_consent_text` on purpose: that one is the
/// recording-consent dialog, a different obligation to a different audience.
/// Sharing an FFI entry between them would be convenient and wrong.
///
/// # Safety
/// `kind_ptr` and `lang_ptr` must be valid null-terminated UTF-8 C strings;
/// `out_buf` must point to at least `buf_len` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_ai_notice_text(
    kind_ptr: *const c_char,
    lang_ptr: *const c_char,
    out_buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if kind_ptr.is_null() || lang_ptr.is_null() {
        return -1;
    }
    let kind = match CStr::from_ptr(kind_ptr).to_str() {
        Ok(s) => s,
        Err(_) => return -1,
    };
    let lang = CStr::from_ptr(lang_ptr).to_str().unwrap_or("en");
    let text = match crate::meeting::ai_notice_text(kind, lang) {
        Some(s) => s,
        None => return -1,
    };
    write_to_buf(&text, out_buf, buf_len)
}

/// Append a recording-consent event to the local audit log
/// (`<config_dir>/consent.jsonl`). `kind` is the host's event tag:
/// "confirmed" / "declined" / "notice_played_locally" / "notice_copied" /
/// "auto_start_confirmed" (older builds also wrote "announced" and
/// "chat_copied"; those lines stay as written). "announced" must never be
/// logged for local playback, which proves nothing about the participants.
/// `lang` (may be
/// null) records which notice language was used. Returns 0, -1 on bad args.
///
/// # Safety
/// `kind_ptr` must be a valid null-terminated UTF-8 C string; `lang_ptr` may
/// be null or a valid null-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_consent_log_event(
    kind_ptr: *const c_char,
    lang_ptr: *const c_char,
) -> c_int {
    if kind_ptr.is_null() {
        return -1;
    }
    let kind = match CStr::from_ptr(kind_ptr).to_str() {
        Ok(s) => s,
        Err(_) => return -1,
    };
    let lang = if lang_ptr.is_null() {
        "en"
    } else {
        CStr::from_ptr(lang_ptr).to_str().unwrap_or("en")
    };
    crate::consent::append_event(kind, lang);
    // Categorical only: coerce the host-provided kind to a known set so no
    // free-form string ever reaches PostHog.
    let kind_static = match kind {
        "shown" => "shown",
        "accepted" => "accepted",
        "cancelled" => "cancelled",
        "announced" => "announced",
        "announce_muted" => "announce_muted",
        "notice_played_locally" => "notice_played_locally",
        "notice_copied" => "notice_copied",
        "auto_start_confirmed" => "auto_start_confirmed",
        "declined" => "declined",
        _ => "other",
    };
    crate::telemetry::track(crate::telemetry::Event::ConsentLogged { kind: kind_static });
    0
}

/// Get the per-install config-dir name as embedded at build time via
/// `DIMMY_CONFIG_NAMESPACE` (default `dimmy`). Native UIs MUST use this
/// instead of deriving the path from the build flavor — since 2026-05-16
/// flavor and config-dir are decoupled (a flavor=staging build that
/// ships under the prod packId keeps the prod config dir so a
/// channel-prerelease auto-update doesn't appear to wipe user data).
/// Reading from `build_flavor()` to derive the dir name produced the
/// 2026-05-16 onboarding-restart bug (C# looked under `dimmy-staging`
/// while Rust read+wrote under `dimmy`). Returns bytes written, or -1.
#[no_mangle]
pub extern "C" fn dimmy_config_dir_name(out_buf: *mut c_char, buf_len: c_int) -> c_int {
    write_to_buf(crate::config_dir_name(), out_buf, buf_len)
}

/// Get the *effective* meeting storage directory as a UTF-8 path. This is
/// the single source every host UI must use to read/write meeting
/// artefacts — never re-derive `<config_dir>/meetings` locally. Resolves
/// the user's `meeting_storage_path` override (with writability fallback
/// to the default) via [`crate::meetings_dir`]. Returns bytes written, or
/// -1 on buffer error / unresolvable config dir.
#[no_mangle]
pub extern "C" fn dimmy_meetings_dir(out_buf: *mut c_char, buf_len: c_int) -> c_int {
    match crate::meetings_dir() {
        Some(p) => write_to_buf(&p.to_string_lossy(), out_buf, buf_len),
        None => -1,
    }
}

/// Get the embedded model catalog as a JSON string (the single source of
/// truth for the cloud models offered per provider — see
/// [`crate::catalog`]). Every host UI builds its model/provider pickers
/// from this so Windows and macOS cannot diverge.
///
/// Contract: returns the *total* byte length of the catalog JSON, always
/// (independent of `buf_len`). Pass `out_buf = null` to query the length
/// without writing. If the return value is `>= buf_len` the buffer was too
/// small and the written content is truncated — allocate `(return + 1)`
/// bytes and call again.
/// Host-side log line -> the shared rotating file logger (`crate::log`), so
/// platform-host diagnostics that otherwise only reach the OS console (e.g.
/// the macOS `[SystemAudio]` capture-path decisions, which go to the unified
/// log, not dimmy.log) land in the file the user can actually retrieve.
/// No-op on null / non-UTF-8 input.
///
/// # Safety
/// `msg_ptr` must be either null or a valid pointer to a NUL-terminated
/// UTF-8 byte string. Caller retains ownership; this function only reads
/// the bytes and returns. Behaviour is undefined for non-NUL-terminated or
/// otherwise invalid pointers.
#[no_mangle]
pub unsafe extern "C" fn dimmy_host_log(msg_ptr: *const c_char) {
    if msg_ptr.is_null() {
        return;
    }
    let msg = unsafe { std::ffi::CStr::from_ptr(msg_ptr) };
    if let Ok(s) = msg.to_str() {
        crate::log(s);
    }
}

#[no_mangle]
pub extern "C" fn dimmy_model_catalog_json(out_buf: *mut c_char, buf_len: c_int) -> c_int {
    let json = crate::catalog::MODEL_CATALOG_JSON;
    let needed = json.len() as c_int;
    if !out_buf.is_null() && buf_len > 0 {
        write_to_buf(json, out_buf, buf_len);
    }
    needed
}

/// Check if recording is active. Returns 1=yes, 0=no.
#[no_mangle]
pub extern "C" fn dimmy_is_recording() -> c_int {
    let st = match try_state() {
        Some(s) => s,
        None => return 0, // polled before init — not recording, not a crash
    };
    st.recording.lock().map(|r| *r as c_int).unwrap_or(0)
}

// ── Local model management ──────────────────────────────────────────

/// Get JSON array of available local models with download status.
/// Returns bytes written or -1.
#[no_mangle]
pub extern "C" fn dimmy_list_local_models(buf: *mut c_char, buf_len: c_int) -> c_int {
    let models: Vec<serde_json::Value> = crate::local_stt::AVAILABLE_MODELS
        .iter()
        .map(|m| {
            serde_json::json!({
                "name": m.name,
                "filename": m.filename,
                "size_mb": m.size_mb,
                "description": m.description,
                "downloaded": crate::local_stt::model_exists(m.filename),
            })
        })
        .collect();
    let json = serde_json::to_string(&models).unwrap_or_default();
    write_to_buf(&json, buf, buf_len)
}

/// Download a model. BLOCKING — run on background thread from native UI.
/// Emits "model_download_progress" events with {"filename":"...","downloaded":N,"total":N}.
/// Returns 0 on success, -1 on error.
///
/// # Safety
/// `filename_ptr` must be a valid null-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_download_model(filename_ptr: *const c_char) -> c_int {
    let filename = {
        if filename_ptr.is_null() {
            return -1;
        }
        match CStr::from_ptr(filename_ptr).to_str() {
            Ok(s) => s.to_string(),
            Err(_) => return -1,
        }
    };

    let slot = model_download_slot(&filename);
    let _busy = slot.lock().unwrap_or_else(|e| e.into_inner());
    // The wait may well have BEEN the download we wanted: whoever held the
    // slot just finished. Don't fetch the same gigabyte twice.
    if crate::local_stt::model_exists(&filename) {
        return 0;
    }

    let fname_clone = filename.clone();
    let Ok(rt) = tokio::runtime::Runtime::new() else {
        return -1;
    };
    let result = rt.block_on(crate::local_stt::download_model(
        &filename,
        move |downloaded, total| {
            let payload = format!(
                r#"{{"filename":"{}","downloaded":{},"total":{}}}"#,
                json_escape_str(&fname_clone),
                downloaded,
                total
            );
            emit_event("model_download_progress", &payload);
        },
    ));

    crate::telemetry::track(crate::telemetry::Event::ModelDownloadCompleted {
        kind: "whisper",
        success: result.is_ok(),
    });
    match result {
        Ok(_) => 0,
        Err(e) => {
            let msg: String = format!("{}", e).chars().take(200).collect();
            emit_event("error", &message_error_payload(&msg));
            -1
        }
    }
}

/// One download at a time per model file.
///
/// Every screen offering a model keeps its own "downloading" flag, so nothing
/// stopped two of them — or the same one re-entered after the user left and
/// came back — from calling `dimmy_download_model` for the SAME file.
/// `download::download_resumable` takes its resume offset from the current
/// `.part` length, so two workers append from different offsets: the part
/// grows and shrinks, the progress bar jumps backwards and the bytes are
/// wrong. Burned 2026-09-22 on the 1.5 GB large-v3 q8 — three overlapping
/// downloads, progress back to 0 twice, and two `download_completed` events
/// for one file.
///
/// The second caller waits for the first and then finds the file already
/// there, so it returns the same success the first one got: no new return
/// code for the hosts to learn, and the UI's progress keeps coming from the
/// single downloader that is really running.
static MODEL_DOWNLOAD_SLOTS: OnceLock<Mutex<std::collections::HashMap<String, Arc<Mutex<()>>>>> =
    OnceLock::new();

pub(crate) fn model_download_slot(filename: &str) -> Arc<Mutex<()>> {
    let map = MODEL_DOWNLOAD_SLOTS.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(
        guard
            .entry(filename.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

/// Check if a specific model is downloaded. Returns 1 if yes, 0 if no.
///
/// # Safety
/// `filename_ptr` must be a valid null-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_model_exists(filename_ptr: *const c_char) -> c_int {
    let filename = {
        if filename_ptr.is_null() {
            return 0;
        }
        match CStr::from_ptr(filename_ptr).to_str() {
            Ok(s) => s,
            Err(_) => return 0,
        }
    };
    if crate::local_stt::model_exists(filename) {
        1
    } else {
        0
    }
}

// ── whisper Core ML encoder (macOS) ─────────────────────────

/// Where the Core ML encoder stands for a given whisper model.
///
/// `{"available":bool,"present":bool,"supported":bool}` — `available` means
/// upstream publishes one for this architecture, `present` that it is
/// unpacked on this machine, `supported` that this build can use it at all.
/// All three are needed to say anything useful: a build without the feature
/// must not offer a 600 MB download that would change nothing.
///
/// # Safety
/// `filename_ptr` must be a valid null-terminated UTF-8 C string; `buf` must
/// point to at least `buf_len` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_coreml_encoder_status(
    filename_ptr: *const c_char,
    buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    let filename = cstr_or_empty(filename_ptr);
    let supported = cfg!(feature = "local-stt-coreml");
    let payload = serde_json::json!({
        "supported": supported,
        "available": supported && crate::coreml_encoder::bundle_available(&filename),
        "present": supported && crate::coreml_encoder::bundle_present(&filename),
        "prepared": supported && crate::coreml_encoder::bundle_prepared(&filename),
        "preparing": supported && crate::coreml_encoder::is_preparing(),
        // The encoder is shared by every quantisation of an architecture, and
        // `coreml_prepare` events are reported under whichever model kicked
        // the work off. A host that knows its own model's bundle can match
        // those events instead of missing a preparation that finished under a
        // sibling quant's name.
        "bundle": crate::coreml_encoder::bundle_name(&filename),
    })
    .to_string();
    write_to_buf(&payload, buf, buf_len)
}

/// Start preparing the Core ML encoder for a whisper model, on demand.
///
/// Preparation otherwise starts at app launch, when the model changes, or
/// right after the bundle is downloaded. None of those covers the case the
/// user actually hits: a bundle that is on disk but was never compiled (the
/// app quit mid-compile, or it failed), where the Settings row could only
/// sit there. Returns 1 when a preparation is now running, 0 when there is
/// nothing to do (no bundle, already prepared, or one is already running),
/// and -2 when this build has no Core ML support.
///
/// # Safety
/// `filename_ptr` must be a valid null-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_coreml_prepare(filename_ptr: *const c_char) -> c_int {
    if !cfg!(feature = "local-stt-coreml") {
        return -2;
    }
    let filename = cstr_or_empty(filename_ptr);
    if filename.is_empty() {
        return 0;
    }
    crate::coreml_encoder::prepare_in_background(&filename);
    c_int::from(crate::coreml_encoder::is_preparing())
}

/// Download + unpack the Core ML encoder for a whisper model.
///
/// Blocking, like `dimmy_download_model`, and reports through the same
/// `model_download_progress` event so a host already showing a bar for the
/// `.bin` needs no second one.
///
/// Returns 0 on success, -1 on failure, -2 when this build cannot use a Core
/// ML encoder — which is NOT an error to show: it just means the fast path
/// is not part of this binary.
///
/// # Safety
/// `filename_ptr` must be a valid null-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_coreml_encoder_download(filename_ptr: *const c_char) -> c_int {
    if !cfg!(feature = "local-stt-coreml") {
        return -2;
    }
    let filename = cstr_or_empty(filename_ptr);
    if filename.is_empty() {
        return -1;
    }
    let fname_clone = filename.clone();
    let rt = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(e) => {
            log(&format!("[CoreML] no runtime: {}", e));
            return -1;
        }
    };
    let result = rt.block_on(crate::coreml_encoder::download(
        &filename,
        move |downloaded, total| {
            let payload = format!(
                r#"{{"filename":"{}","downloaded":{},"total":{}}}"#,
                json_escape_str(&fname_clone),
                downloaded,
                total
            );
            emit_event("model_download_progress", &payload);
        },
    ));
    crate::telemetry::track(crate::telemetry::Event::ModelDownloadCompleted {
        kind: "whisper_coreml",
        success: result.is_ok(),
    });
    match result {
        Ok(_) => {
            crate::coreml_encoder::prepare_in_background(&filename);
            0
        }
        Err(e) => {
            let msg: String = format!("{}", e).chars().take(200).collect();
            emit_event("error", &message_error_payload(&msg));
            -1
        }
    }
}

// ── Local LLM model management ─────────────────────────────────────

/// List available local LLM models as JSON array.
#[no_mangle]
pub extern "C" fn dimmy_list_llm_models(buf: *mut c_char, buf_len: c_int) -> c_int {
    if buf.is_null() || buf_len <= 0 {
        return -1;
    }
    let models: Vec<serde_json::Value> = crate::local_llm::AVAILABLE_LLM_MODELS
        .iter()
        .map(|m| {
            serde_json::json!({
                "name": m.name,
                "filename": m.filename,
                "size_mb": m.size_mb,
                "description": m.description,
                "downloaded": crate::local_llm::model_exists(m.filename),
            })
        })
        .collect();
    let json = serde_json::to_string(&models).unwrap_or_default();
    write_to_buf(&json, buf, buf_len)
}

/// Download an LLM model. BLOCKING — run on background thread from native UI.
/// Emits "llm_model_download_progress" events.
/// Returns 0 on success, -1 on error.
///
/// # Safety
/// `filename_ptr` must be a valid null-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_download_llm_model(filename_ptr: *const c_char) -> c_int {
    let filename = {
        if filename_ptr.is_null() {
            return -1;
        }
        match CStr::from_ptr(filename_ptr).to_str() {
            Ok(s) => s.to_string(),
            Err(_) => return -1,
        }
    };

    let slot = model_download_slot(&filename);
    let _busy = slot.lock().unwrap_or_else(|e| e.into_inner());
    if crate::local_llm::model_exists(&filename) {
        return 0;
    }

    let fname_clone = filename.clone();
    let Ok(rt) = tokio::runtime::Runtime::new() else {
        return -1;
    };
    let result = rt.block_on(crate::local_llm::download_model(
        &filename,
        move |downloaded, total| {
            let payload = format!(
                r#"{{"filename":"{}","downloaded":{},"total":{}}}"#,
                json_escape_str(&fname_clone),
                downloaded,
                total
            );
            emit_event("llm_model_download_progress", &payload);
        },
    ));

    crate::telemetry::track(crate::telemetry::Event::ModelDownloadCompleted {
        kind: "llm",
        success: result.is_ok(),
    });
    match result {
        Ok(_) => 0,
        Err(e) => {
            let msg: String = format!("{}", e).chars().take(200).collect();
            emit_event("error", &message_error_payload(&msg));
            -1
        }
    }
}

/// Check if a specific LLM model is downloaded. Returns 1 if yes, 0 if no.
///
/// # Safety
/// `filename_ptr` must be a valid null-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_llm_model_exists(filename_ptr: *const c_char) -> c_int {
    let filename = {
        if filename_ptr.is_null() {
            return 0;
        }
        match CStr::from_ptr(filename_ptr).to_str() {
            Ok(s) => s,
            Err(_) => return 0,
        }
    };
    if crate::local_llm::model_exists(filename) {
        1
    } else {
        0
    }
}

// ── Parakeet TDT v3 FP32 (local STT, alternative to whisper.cpp) ────
//
// Three exports: presence check, blocking download with progress
// events, and direct PCM → text. Mirrors the whisper.cpp shape so the
// UI can treat them as parallel local backends. All gated behind the
// `local-stt-parakeet` cargo feature; without it, transcribe returns
// a clear error and the others return false / no-op.

/// Returns 1 if the Parakeet model bundle is on disk and complete,
/// 0 otherwise. Used by Settings to decide whether to show a download
/// CTA or let the user pick Parakeet as the active local backend.
#[no_mangle]
pub extern "C" fn dimmy_parakeet_bundle_present() -> c_int {
    if crate::parakeet::active_bundle_present() {
        1
    } else {
        0
    }
}

/// Download the Parakeet TDT v3 FP32 bundle (~2.5 GB) into the
/// dimmy config dir. BLOCKING — call from a background thread.
/// Emits `parakeet_bundle_download_progress` events as
/// `{"downloaded":N,"total":N}`. Returns 0 on success, -1 on error;
/// on -1 also emits an `error` event with a short message.
#[no_mangle]
pub extern "C" fn dimmy_parakeet_download_bundle() -> c_int {
    let slot = model_download_slot(crate::download_center::PARAKEET_ID);
    let _busy = slot.lock().unwrap_or_else(|e| e.into_inner());
    if crate::parakeet::active_bundle_present() {
        return 0;
    }
    let Ok(rt) = tokio::runtime::Runtime::new() else {
        return -1;
    };
    let result = rt.block_on(crate::parakeet::download_active_bundle(
        |downloaded, total| {
            let payload = format!(r#"{{"downloaded":{},"total":{}}}"#, downloaded, total);
            emit_event("parakeet_bundle_download_progress", &payload);
        },
    ));
    crate::telemetry::track(crate::telemetry::Event::ModelDownloadCompleted {
        kind: "parakeet",
        success: result.is_ok(),
    });
    match result {
        Ok(()) => 0,
        Err(e) => {
            let msg: String = format!("{}", e).chars().take(200).collect();
            // Also to the log: this used to reach the host ONLY as an event,
            // so every failed bundle download left dimmy.log silent and the
            // reason had to be pulled out of the running DLL by hand.
            log(&format!("[Parakeet download] {}", msg));
            emit_event("error", &message_error_payload(&msg));
            -1
        }
    }
}

// -- Speaker diarization ----------------------------------------------

/// 1 when the diarization model (both graphs) is on disk, 0 otherwise.
#[no_mangle]
pub extern "C" fn dimmy_diarization_model_present() -> c_int {
    crate::diarize::model_present() as c_int
}

/// Download the diarization model (~104 MB). BLOCKING — call from a
/// background thread. Progress arrives as `diarization_download_progress`
/// events (`{"downloaded":N,"total":N}`). 0 = ready, -1 = failed (an `error`
/// event carries the reason).
#[no_mangle]
pub extern "C" fn dimmy_diarization_download() -> c_int {
    let Ok(rt) = tokio::runtime::Runtime::new() else {
        return -1;
    };
    const EMIT_EVERY: u64 = 1 << 20;
    let last = std::sync::atomic::AtomicU64::new(0);
    let result = rt.block_on(crate::diarize::download(|done, total| {
        let prev = last.load(std::sync::atomic::Ordering::Relaxed);
        if done.saturating_sub(prev) >= EMIT_EVERY || done >= total {
            last.store(done, std::sync::atomic::Ordering::Relaxed);
            emit_event(
                "diarization_download_progress",
                &format!(r#"{{"downloaded":{},"total":{}}}"#, done, total),
            );
        }
    }));
    crate::telemetry::track(crate::telemetry::Event::ModelDownloadCompleted {
        kind: "diarization",
        success: result.is_ok(),
    });
    match result {
        Ok(()) => 0,
        Err(e) => {
            let msg: String = e.chars().take(200).collect();
            log(&format!("[Diarize download] {}", msg));
            emit_event("error", &message_error_payload(&msg));
            -1
        }
    }
}

/// Rename a diarized speaker of the meeting in `dir`: rewrites its label in
/// `transcripts.txt` and `speakers.json`. rc: 0 ok, -1 bad args, -2 unknown
/// speaker id, -3 io error, -4 invalid name (empty, >40 chars, brackets, or a
/// reserved label like "mic"), -5 another speaker already has that name.
///
/// # Safety
/// All pointers must be valid NUL-terminated C strings.
#[no_mangle]
pub unsafe extern "C" fn dimmy_meeting_rename_speaker(
    dir_ptr: *const c_char,
    id_ptr: *const c_char,
    name_ptr: *const c_char,
) -> c_int {
    if dir_ptr.is_null() || id_ptr.is_null() || name_ptr.is_null() {
        return -1;
    }
    let (Ok(dir), Ok(id), Ok(name)) = (
        CStr::from_ptr(dir_ptr).to_str(),
        CStr::from_ptr(id_ptr).to_str(),
        CStr::from_ptr(name_ptr).to_str(),
    ) else {
        return -1;
    };
    use crate::diarize::RenameError;
    match crate::diarize::rename_speaker(std::path::Path::new(dir), id, name) {
        Ok(_) => 0,
        Err(RenameError::NotFound) => -2,
        Err(RenameError::Io(e)) => {
            log(&format!(
                "[Diarize] rename failed: {}",
                crate::truncate_utf8(&e, 200)
            ));
            -3
        }
        Err(RenameError::InvalidName) => -4,
        Err(RenameError::Duplicate) => -5,
    }
}

/// Pre-load the Parakeet sessions + run a tiny dummy inference so the
/// user's first real recording doesn't pay the ~6 s cold path. BLOCKING —
/// call from a background thread. Returns 0 on success, -1 on error
/// (most commonly "bundle not present" — caller should guard).
#[no_mangle]
pub extern "C" fn dimmy_parakeet_warmup() -> c_int {
    match crate::parakeet::warmup() {
        Ok(()) => 0,
        Err(e) => {
            log(&format!("[Parakeet warmup] {}", e));
            -1
        }
    }
}

// -- Qwen3-ASR ---------------------------------------------------------

/// JSON array of the Qwen3-ASR variants, with per-entry download status.
/// Same shape as `dimmy_list_local_models` so the pickers can share code,
/// except `size_mb` covers BOTH halves: the model and its audio projector
/// are downloaded and used as a pair.
#[no_mangle]
pub extern "C" fn dimmy_qwen_asr_models_json(buf: *mut c_char, buf_len: c_int) -> c_int {
    let models: Vec<serde_json::Value> = crate::qwen_asr::AVAILABLE_MODELS
        .iter()
        .filter(|m| crate::qwen_asr::available(m))
        .map(|m| {
            serde_json::json!({
                "name": m.name,
                "filename": m.model_file,
                "size_mb": m.size_mb,
                "description": m.description,
                "downloaded": crate::qwen_asr::bundle_present(m.model_file),
            })
        })
        .collect();
    let json = serde_json::to_string(&models).unwrap_or_default();
    write_to_buf(&json, buf, buf_len)
}

/// 1 when BOTH halves of the named variant are on disk, 0 otherwise.
///
/// # Safety
/// `model_ptr` must be a valid null-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_qwen_asr_bundle_present(model_ptr: *const c_char) -> c_int {
    if model_ptr.is_null() {
        return 0;
    }
    let Ok(model) = CStr::from_ptr(model_ptr).to_str() else {
        return 0;
    };
    if crate::qwen_asr::bundle_present(model) {
        1
    } else {
        0
    }
}

/// Download both halves of the named variant. BLOCKING -- call from a
/// background thread. Emits `qwen_asr_download_progress` as
/// `{"filename":"...","downloaded":N,"total":N}`, where the numbers cover
/// the pair so the bar does not restart halfway. Returns 0, or -1 on error.
///
/// # Safety
/// `model_ptr` must be a valid null-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_qwen_asr_download(model_ptr: *const c_char) -> c_int {
    if model_ptr.is_null() {
        return -1;
    }
    let Ok(model) = CStr::from_ptr(model_ptr).to_str() else {
        return -1;
    };
    let model = model.to_string();
    let slot = model_download_slot(&format!("qwen:{}", model));
    let _busy = slot.lock().unwrap_or_else(|e| e.into_inner());
    if crate::qwen_asr::bundle_present(&model) {
        return 0;
    }
    let reported = model.clone();
    let Ok(rt) = tokio::runtime::Runtime::new() else {
        return -1;
    };
    let result = rt.block_on(crate::qwen_asr::download_bundle(
        &model,
        move |downloaded, total| {
            let payload = format!(
                r#"{{"filename":"{}","downloaded":{},"total":{}}}"#,
                reported, downloaded, total
            );
            emit_event("qwen_asr_download_progress", &payload);
        },
    ));
    crate::telemetry::track(crate::telemetry::Event::ModelDownloadCompleted {
        kind: "qwen-asr",
        success: result.is_ok(),
    });
    match result {
        Ok(()) => 0,
        Err(e) => {
            log(&format!("[QwenASR download] {}", e));
            emit_event("error", r#"{"message":"Qwen3-ASR download failed"}"#);
            -1
        }
    }
}

// -- Whistle (CPU-only fourth local STT backend) ------------------------

/// 1 when the Whistle model and engine are on disk, 0 when they are not,
/// -1 when no engine exists for this platform (hosts hide the entry).
#[no_mangle]
pub extern "C" fn dimmy_whistle_status() -> c_int {
    if !crate::whistle::engine_available() {
        -1
    } else {
        crate::whistle::bundle_present() as c_int
    }
}

/// Size of the Whistle download (model + engine) in MB, for the pickers.
#[no_mangle]
pub extern "C" fn dimmy_whistle_size_mb() -> c_int {
    crate::whistle::size_mb() as c_int
}

/// Download the Whistle model and engine. BLOCKING -- call from a
/// background thread. Emits `whistle_download_progress` as
/// `{"downloaded":N,"total":N}`. Returns 0, or -1 on error.
#[no_mangle]
pub extern "C" fn dimmy_whistle_download() -> c_int {
    let slot = model_download_slot(crate::download_center::WHISTLE_ID);
    let _busy = slot.lock().unwrap_or_else(|e| e.into_inner());
    if crate::whistle::bundle_present() {
        return 0;
    }
    let Ok(rt) = tokio::runtime::Runtime::new() else {
        return -1;
    };
    let result = rt.block_on(crate::whistle::download_bundle(|downloaded, total| {
        let payload = format!(r#"{{"downloaded":{},"total":{}}}"#, downloaded, total);
        emit_event("whistle_download_progress", &payload);
    }));
    crate::telemetry::track(crate::telemetry::Event::ModelDownloadCompleted {
        kind: "whistle",
        success: result.is_ok(),
    });
    match result {
        Ok(()) => 0,
        Err(e) => {
            let msg: String = format!("{}", e).chars().take(200).collect();
            log(&format!("[Whistle download] {}", msg));
            emit_event("error", &message_error_payload(&msg));
            -1
        }
    }
}

// -- Nemotron (fifth local STT backend, live streaming) -----------------

/// 1 when the Nemotron model and an engine build are on disk, 0 when they
/// are not, -1 when no engine exists for this platform (hosts hide it).
#[no_mangle]
pub extern "C" fn dimmy_nemotron_status() -> c_int {
    if !crate::nemotron::engine_available() {
        -1
    } else {
        crate::nemotron::bundle_present() as c_int
    }
}

/// Size of the Nemotron download (model, diarizer, engine) in MB.
#[no_mangle]
pub extern "C" fn dimmy_nemotron_size_mb() -> c_int {
    crate::nemotron::size_mb() as c_int
}

/// 1 when the full-precision Nemotron model is on disk (and so in use), 0 when
/// it is not, -1 when this machine has no GPU build to run it (hosts hide it).
#[no_mangle]
pub extern "C" fn dimmy_nemotron_full_status() -> c_int {
    if !crate::nemotron::full_precision_available() {
        -1
    } else {
        crate::nemotron::full_precision_present() as c_int
    }
}

/// Size of the full-precision Nemotron model in MB.
#[no_mangle]
pub extern "C" fn dimmy_nemotron_full_size_mb() -> c_int {
    crate::nemotron::full_precision_size_mb() as c_int
}

/// 1 when the model picked in Settings differs from the one already loaded on
/// the GPU, which stays until Dimmy restarts; 0 otherwise.
#[no_mangle]
pub extern "C" fn dimmy_nemotron_restart_needed() -> c_int {
    crate::nemotron::restart_needed() as c_int
}

/// Download the full-precision Nemotron model. BLOCKING -- call from a
/// background thread. Emits `nemotron_download_progress`. Returns 0, or -1.
#[no_mangle]
pub extern "C" fn dimmy_nemotron_full_download() -> c_int {
    let slot = model_download_slot(crate::download_center::NEMOTRON_F32_ID);
    let _busy = slot.lock().unwrap_or_else(|e| e.into_inner());
    if crate::nemotron::full_precision_present() {
        return 0;
    }
    let Ok(rt) = tokio::runtime::Runtime::new() else {
        return -1;
    };
    let result = rt.block_on(crate::nemotron::download_full_precision(
        |downloaded, total| {
            let payload = format!(r#"{{"downloaded":{},"total":{}}}"#, downloaded, total);
            emit_event("nemotron_download_progress", &payload);
        },
    ));
    crate::telemetry::track(crate::telemetry::Event::ModelDownloadCompleted {
        kind: "nemotron",
        success: result.is_ok(),
    });
    match result {
        Ok(()) => 0,
        Err(e) => {
            log(&format!("[Nemotron] F32 download failed: {e}"));
            crate::telemetry::report(
                crate::telemetry::Subsystem::Download,
                "failed",
                "nemotron_f32",
                &e.to_string(),
            );
            -1
        }
    }
}

/// The model picked in Settings, for `nemotron::running_model`. False before
/// init: the benchmarks and smoke tools choose with DIMMY_NEMOTRON_F32 instead.
pub fn nemotron_f32_selected() -> bool {
    GLOBAL_STATE.get().is_some_and(|st| {
        st.nemotron_model
            .lock()
            .is_ok_and(|m| m.as_str() == crate::nemotron::MODEL_CHOICE_F32)
    })
}

/// Download Nemotron. BLOCKING -- call from a background thread. Emits
/// `nemotron_download_progress` as `{"downloaded":N,"total":N}`.
/// Returns 0, or -1 on error.
#[no_mangle]
pub extern "C" fn dimmy_nemotron_download() -> c_int {
    let slot = model_download_slot(crate::download_center::NEMOTRON_ID);
    let _busy = slot.lock().unwrap_or_else(|e| e.into_inner());
    if crate::nemotron::bundle_present() && crate::nemotron::diarizer_present() {
        return 0;
    }
    let Ok(rt) = tokio::runtime::Runtime::new() else {
        return -1;
    };
    let result = rt.block_on(crate::nemotron::download_bundle(|downloaded, total| {
        let payload = format!(r#"{{"downloaded":{},"total":{}}}"#, downloaded, total);
        emit_event("nemotron_download_progress", &payload);
    }));
    crate::telemetry::track(crate::telemetry::Event::ModelDownloadCompleted {
        kind: "nemotron",
        success: result.is_ok(),
    });
    match result {
        Ok(()) => 0,
        Err(e) => {
            let msg: String = format!("{}", e).chars().take(200).collect();
            log(&format!("[Nemotron download] {}", msg));
            emit_event("error", &message_error_payload(&msg));
            -1
        }
    }
}

// -- Download center (one queue for every on-device model) ------------

/// Queue a download of the on-device model `id` (the On-device row id: a
/// whisper `.bin`, an LLM `.gguf`, `parakeet:fp32`, `whistle` or `qwen:<file>`).
/// Non-blocking. State arrives as `model_download` events
/// (`{"id","state","done","total","error"?}`). rc: 0 queued, 1 already
/// queued or downloading, -1 bad or unknown id.
///
/// # Safety
/// `id_ptr` must be a valid null-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_model_download_enqueue(id_ptr: *const c_char) -> c_int {
    if id_ptr.is_null() {
        return -1;
    }
    let Ok(id) = CStr::from_ptr(id_ptr).to_str() else {
        return -1;
    };
    if !crate::download_center::is_known_id(id) {
        return -1;
    }
    match crate::download_center::global().enqueue(id) {
        crate::download_center::Enqueued::New => 0,
        crate::download_center::Enqueued::AlreadyActive => 1,
    }
}

/// Cancel a queued or running download. The partial file stays, so a later
/// enqueue resumes it. rc: 0 cancelled, -1 nothing to cancel under `id`.
///
/// # Safety
/// `id_ptr` must be a valid null-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_model_download_cancel(id_ptr: *const c_char) -> c_int {
    if id_ptr.is_null() {
        return -1;
    }
    let Ok(id) = CStr::from_ptr(id_ptr).to_str() else {
        return -1;
    };
    if id.is_empty() || !crate::download_center::global().cancel(id) {
        return -1;
    }
    0
}

/// Delete an On-device model from disk, partial download included; a loaded
/// copy is dropped from memory first. Blocking (it waits for an inference in
/// progress to finish): call it off the UI thread. On success hosts get a
/// `model_download` event with state `deleted`.
/// rc: 0 removed, 1 nothing was on disk, 2 queued/downloading (cancel first),
/// -1 unknown id, -2 could not remove (in use / IO; see the log),
/// -3 not deletable from Dimmy (Qwen on the Neural Engine, owned by FluidAudio).
///
/// # Safety
/// `id_ptr` must be a valid null-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_model_delete(id_ptr: *const c_char) -> c_int {
    if id_ptr.is_null() {
        return -1;
    }
    let Ok(id) = CStr::from_ptr(id_ptr).to_str() else {
        return -1;
    };
    if !crate::download_center::is_known_id(id) {
        return -1;
    }
    if !crate::download_center::is_deletable_id(id) {
        return -3;
    }
    match crate::download_center::global().delete(id) {
        crate::download_center::Deleted::Removed => 0,
        crate::download_center::Deleted::NothingOnDisk => 1,
        crate::download_center::Deleted::Busy => 2,
        crate::download_center::Deleted::Failed(e) => {
            log(&format!("[Download center] delete {} failed: {}", id, e));
            -2
        }
    }
}

/// Every job the center knows, as a JSON array of `model_download` payloads.
/// Read once when a page opens; the events keep it current afterwards.
/// rc: bytes written, -1 bad buffer.
#[no_mangle]
pub extern "C" fn dimmy_model_download_snapshot_json(buf: *mut c_char, buf_len: c_int) -> c_int {
    let json = crate::download_center::global().snapshot_json();
    write_to_buf(&json, buf, buf_len)
}

/// Transcribe a 16 kHz mono f32 PCM buffer with Parakeet. Writes the
/// UTF-8 result into `buf` (null-terminated, truncated if buf_len is
/// too small). Returns the number of bytes written (excluding the
/// terminator), or -1 on error. The model is loaded lazily on the
/// first call and stays cached for the process lifetime.
///
/// # Safety
/// `pcm_ptr` must point to `pcm_len` valid `f32` samples (or be null
/// when pcm_len == 0). `buf` must be writable for `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_parakeet_transcribe(
    pcm_ptr: *const c_float,
    pcm_len: c_int,
    buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if buf.is_null() || buf_len <= 0 {
        return -1;
    }
    if pcm_len < 0 {
        return -1;
    }
    let pcm: &[f32] = if pcm_len == 0 {
        &[]
    } else {
        if pcm_ptr.is_null() {
            return -1;
        }
        std::slice::from_raw_parts(pcm_ptr, pcm_len as usize)
    };

    match crate::parakeet::transcribe(pcm) {
        Ok(text) => write_to_buf(&text, buf, buf_len),
        Err(e) => {
            let msg: String = format!("{}", e).chars().take(200).collect();
            emit_event("error", &message_error_payload(&msg));
            -1
        }
    }
}

// ── History ─────────────────────────────────────────────────────────

/// Helper: serialize a slice of Transcripts to a JSON array string.
fn transcripts_to_json(transcripts: &[crate::history::Transcript]) -> String {
    let arr: Vec<serde_json::Value> = transcripts
        .iter()
        .map(|t| {
            serde_json::json!({
                "id": t.id,
                "text": t.text,
                "language": t.language,
                "timestamp": t.timestamp,
                "duration": t.duration,
                "word_count": t.word_count,
                // v2 fields — null when the row predates the migration
                // (older transcripts) or the field wasn't applicable
                // (e.g. no LLM run, no audio retention).
                "enhanced_text": t.enhanced_text,
                "audio_path": t.audio_path,
                "app_process_name": t.app_process_name,
                "app_bundle_id": t.app_bundle_id,
                "llm_style": t.llm_style,
                "llm_translate_to": t.llm_translate_to,
                "size_bytes": t.size_bytes,
                "word_timestamps": t.word_timestamps,
            })
        })
        .collect();
    serde_json::to_string(&arr).unwrap_or_default()
}

/// Save a transcript to history. Returns transcript ID or -1 on error.
///
/// # Safety
/// `text_ptr` and `language_ptr` must be valid null-terminated UTF-8 C strings
/// (language_ptr may be null, defaults to "en").
#[no_mangle]
pub unsafe extern "C" fn dimmy_history_save(
    text_ptr: *const c_char,
    language_ptr: *const c_char,
    duration: f64,
) -> c_int {
    let text = {
        if text_ptr.is_null() {
            return -1;
        }
        match CStr::from_ptr(text_ptr).to_str() {
            Ok(s) => s,
            Err(_) => return -1,
        }
    };
    let language = {
        if language_ptr.is_null() {
            "en"
        } else {
            CStr::from_ptr(language_ptr).to_str().unwrap_or("en")
        }
    };
    // HistoryStore::save asserts these; a host bug must cost an rc, not the app.
    if text.trim().is_empty() || !duration.is_finite() || duration < 0.0 {
        return -1;
    }
    let language = if language.trim().is_empty() {
        "en"
    } else {
        language
    };

    let st = state();
    if let Ok(guard) = st.history_store.lock() {
        if let Some(ref store) = *guard {
            match store.save(text, language, duration) {
                Ok(id) => id as c_int,
                Err(_) => -1,
            }
        } else {
            -1
        }
    } else {
        -1
    }
}

/// Get recent transcripts as JSON array. Returns bytes written or -1.
#[no_mangle]
pub extern "C" fn dimmy_history_recent(limit: c_int, buf: *mut c_char, buf_len: c_int) -> c_int {
    let st = state();
    if let Ok(guard) = st.history_store.lock() {
        if let Some(ref store) = *guard {
            match store.recent(limit) {
                Ok(transcripts) => {
                    let json = transcripts_to_json(&transcripts);
                    write_to_buf(&json, buf, buf_len)
                }
                Err(_) => -1,
            }
        } else {
            -1
        }
    } else {
        -1
    }
}

/// Search transcripts via FTS5. Returns JSON array or -1.
///
/// # Safety
/// `query_ptr` must be a valid null-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_history_search(
    query_ptr: *const c_char,
    limit: c_int,
    buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    let query = {
        if query_ptr.is_null() {
            return -1;
        }
        match CStr::from_ptr(query_ptr).to_str() {
            Ok(s) => s,
            Err(_) => return -1,
        }
    };
    let st = state();
    if let Ok(guard) = st.history_store.lock() {
        if let Some(ref store) = *guard {
            match store.search(query, limit) {
                Ok(transcripts) => {
                    let json = transcripts_to_json(&transcripts);
                    write_to_buf(&json, buf, buf_len)
                }
                Err(_) => -1,
            }
        } else {
            -1
        }
    } else {
        -1
    }
}

/// Update the enhanced_text column for a row. Async follow-up after
/// the LLM rewrite finishes. Returns 0 on success, -1 on any error.
///
/// # Safety
/// `text_ptr` must be a valid null-terminated UTF-8 C string (or null
/// to clear the field).
#[no_mangle]
pub unsafe extern "C" fn dimmy_history_update_enhanced(
    id: c_int,
    text_ptr: *const c_char,
) -> c_int {
    let text = if text_ptr.is_null() {
        ""
    } else {
        match CStr::from_ptr(text_ptr).to_str() {
            Ok(s) => s,
            Err(_) => return -1,
        }
    };
    let st = state();
    if let Ok(guard) = st.history_store.lock() {
        if let Some(ref store) = *guard {
            return match store.update_enhanced(id as i64, text) {
                Ok(_) => 0,
                Err(_) => -1,
            };
        }
    }
    -1
}

/// Set the word_timestamps JSON column for a row. Caller serialises
/// the `[{"word":...,"start_ms":...,"end_ms":...}, ...]` array.
/// Empty/null clears the field. Returns 0 on success, -1 on error.
///
/// # Safety
/// `json_ptr` must be a valid null-terminated UTF-8 C string (or null).
#[no_mangle]
pub unsafe extern "C" fn dimmy_history_update_word_timestamps(
    id: c_int,
    json_ptr: *const c_char,
) -> c_int {
    let json = if json_ptr.is_null() {
        ""
    } else {
        match CStr::from_ptr(json_ptr).to_str() {
            Ok(s) => s,
            Err(_) => return -1,
        }
    };
    let st = state();
    if let Ok(guard) = st.history_store.lock() {
        if let Some(ref store) = *guard {
            return match store.update_word_timestamps(id as i64, json) {
                Ok(_) => 0,
                Err(_) => -1,
            };
        }
    }
    -1
}

/// Update the audio_path + size_bytes columns for a row. Called by
/// the audio retention layer once a recording's PCM is on disk.
///
/// # Safety
/// `path_ptr` must be a valid null-terminated UTF-8 C string (or null
/// to unlink).
#[no_mangle]
pub unsafe extern "C" fn dimmy_history_update_audio(
    id: c_int,
    path_ptr: *const c_char,
    size_bytes: i64,
) -> c_int {
    let path = if path_ptr.is_null() {
        ""
    } else {
        match CStr::from_ptr(path_ptr).to_str() {
            Ok(s) => s,
            Err(_) => return -1,
        }
    };
    let st = state();
    if let Ok(guard) = st.history_store.lock() {
        if let Some(ref store) = *guard {
            return match store.update_audio(id as i64, path, size_bytes) {
                Ok(_) => 0,
                Err(_) => -1,
            };
        }
    }
    -1
}

/// Delete a transcript by ID. Returns 0 on success, -1 on error.
#[no_mangle]
pub extern "C" fn dimmy_history_delete(id: c_int) -> c_int {
    let st = state();
    if let Ok(guard) = st.history_store.lock() {
        if let Some(ref store) = *guard {
            match store.delete(id as i64) {
                Ok(_) => 0,
                Err(_) => -1,
            }
        } else {
            -1
        }
    } else {
        -1
    }
}

// ── Hotkey (low-level keyboard hook) ─────────────────────────────

/// Install the global keyboard hook. The hook runs on a background thread
/// with its own message pump. Later calls are no-ops.
#[no_mangle]
pub extern "C" fn dimmy_hotkey_install() {
    crate::hotkey::install(|msg| crate::log(&format!("[Hotkey] {}", msg)));
}

/// Set the shortcut combo, e.g. "Win+Alt", "Ctrl+Shift+X".
///
/// # Safety
/// `combo_ptr` must be a valid null-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_hotkey_set(combo_ptr: *const c_char) {
    if combo_ptr.is_null() {
        return;
    }
    if let Ok(combo) = CStr::from_ptr(combo_ptr).to_str() {
        if crate::hotkey::set_shortcut(combo) {
            crate::log(&format!("[Hotkey] set_shortcut(\"{}\")", combo));
        } else {
            crate::log(&format!(
                "[Hotkey] set_shortcut(\"{}\") cannot be bound, using the default",
                combo
            ));
        }
    }
}

/// Set (or clear) the optional dedicated command-mode shortcut. This runs on
/// the SAME low-level keyboard hook as the dictation shortcut, so it supports
/// the identical combo grammar (modifier-only like "Win+Alt", modifier+key,
/// 2-modifiers+key) AND both toggle + push-to-talk semantics. A null/empty/
/// unparseable combo DISABLES the command hotkey.
///
/// # Safety
/// `combo_ptr` must be null or a valid null-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_hotkey_set_command(combo_ptr: *const c_char) {
    if combo_ptr.is_null() {
        crate::hotkey::set_command_shortcut("");
        crate::log("[Hotkey] set_command_shortcut(disabled)");
        return;
    }
    if let Ok(combo) = CStr::from_ptr(combo_ptr).to_str() {
        crate::hotkey::set_command_shortcut(combo);
        crate::log(&format!("[Hotkey] set_command_shortcut(\"{}\")", combo));
    }
}

/// Set (or clear) the optional "execute" shortcut (PC actions experiment).
/// Same grammar and semantics as the command shortcut; null/empty disables it.
///
/// # Safety
/// `combo_ptr` must be null or a valid null-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_hotkey_set_execute(combo_ptr: *const c_char) {
    let combo = if combo_ptr.is_null() {
        ""
    } else {
        CStr::from_ptr(combo_ptr).to_str().unwrap_or("")
    };
    crate::hotkey::set_execute_shortcut(combo);
    crate::log(&format!("[Hotkey] set_execute_shortcut(\"{}\")", combo));
}

/// The Claude model the PC-actions planner uses: Haiku, the fastest.
fn pc_planner_model() -> String {
    // The planner always runs on the Claude CLI, so it never follows the
    // dictation LLM: with a Groq model there the CLI refused every plan.
    "haiku".to_string()
}

/// One HTTPS client for the fast PC planner, kept so the commands of a
/// session reuse its TLS connection instead of paying a handshake each.
static PC_HTTP: std::sync::OnceLock<reqwest::blocking::Client> = std::sync::OnceLock::new();

const PC_FAST_BASE: &str = "https://api.groq.com/openai/v1";

/// The provider refused this network (HTTP 403: it does that to a VPN's
/// address, 2026-11-10). Asking again costs every command a round trip, so
/// the session stops asking; the next session tries once more.
static PC_FAST_REFUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn pc_http() -> Option<&'static reqwest::blocking::Client> {
    if PC_HTTP.get().is_none() {
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .ok()?;
        let _ = PC_HTTP.set(client);
    }
    PC_HTTP.get()
}

/// The user's Groq key, when there is one (the cloud-STT key counts: one
/// key per provider). DIMMY_PC_FAST=0 keeps every plan on the Claude CLI.
fn pc_fast_key() -> Option<String> {
    if std::env::var("DIMMY_PC_FAST").is_ok_and(|v| v == "0") {
        return None;
    }
    if PC_FAST_REFUSED.load(std::sync::atomic::Ordering::SeqCst) {
        return None;
    }
    let st = try_state()?;
    let use_kr = st.use_keyring.lock().map(|k| *k).unwrap_or(false);
    load_key_any_scope(
        &st.key_store,
        Provider::Groq,
        KeyringScope::Llm(Provider::Groq),
        use_kr,
    )
}

/// Open the planner's connection while the user is still talking.
fn pc_fast_prewarm() {
    std::thread::spawn(|| {
        PC_FAST_REFUSED.store(false, std::sync::atomic::Ordering::SeqCst);
        let (Some(key), Some(http)) = (pc_fast_key(), pc_http()) else {
            return;
        };
        let t = std::time::Instant::now();
        let answer = match http
            .get(format!("{PC_FAST_BASE}/models"))
            .bearer_auth(key)
            .send()
        {
            Ok(r) => {
                let status = r.status().as_u16();
                PC_FAST_REFUSED.store(status == 403, std::sync::atomic::Ordering::SeqCst);
                format!("HTTP {status}")
            }
            Err(e) => crate::truncate_utf8(&e.to_string(), 200).to_string(),
        };
        log(&format!(
            "[PcControl] fast planner connection: {answer} in {} ms",
            t.elapsed().as_millis()
        ));
    });
}

/// The PC planner over HTTPS: the same prompt the Claude CLI gets, answered
/// in a fraction of the time. None when there is no key or the call fails;
/// the caller then asks Claude.
fn pc_fast_plan(prompt: &str) -> Option<String> {
    assert!(!prompt.is_empty(), "pc_fast_plan: empty prompt");
    let key = pc_fast_key()?;
    let model =
        std::env::var("DIMMY_PC_FAST_MODEL").unwrap_or_else(|_| "openai/gpt-oss-20b".into());
    let mut body = serde_json::json!({
        "model": model,
        "messages": [{ "role": "user", "content": prompt }],
        "temperature": 0,
        "max_completion_tokens": 1024,
        "response_format": { "type": "json_object" },
    });
    // gpt-oss thinks before it answers; a plan needs little of it.
    if model.contains("gpt-oss") {
        body["reasoning_effort"] = "low".into();
    }
    let t = std::time::Instant::now();
    let answer = match pc_http()?
        .post(format!("{PC_FAST_BASE}/chat/completions"))
        .bearer_auth(key)
        .json(&body)
        .send()
    {
        Ok(r) if r.status().is_success() => r.json::<serde_json::Value>().ok().and_then(|v| {
            v["choices"][0]["message"]["content"]
                .as_str()
                .map(str::to_string)
        }),
        Ok(r) => {
            let status = r.status();
            PC_FAST_REFUSED.store(status.as_u16() == 403, std::sync::atomic::Ordering::SeqCst);
            let text = r.text().unwrap_or_default();
            log(&format!(
                "[PcControl] fast planner HTTP {status}: {}",
                crate::truncate_utf8(&text, 200)
            ));
            None
        }
        Err(e) => {
            log(&format!(
                "[PcControl] fast planner failed: {}",
                crate::truncate_utf8(&e.to_string(), 200)
            ));
            None
        }
    };
    log(&format!(
        "[PcControl] fast planner {model}: answer={} in {} ms",
        answer.is_some(),
        t.elapsed().as_millis()
    ));
    answer.filter(|a| !a.trim().is_empty())
}

/// The language an execute session listens in. With no language set, the
/// recognizer guesses from the first words, and a two-word command gave it
/// too little: "apri il browser" came back as "āprī browzer" and once in
/// Devanagari (2026-11-08). The user's Windows locale decides instead, when
/// it is a language the command rules know. DIMMY_PC_LANG overrides
/// ("auto" = let the recognizer guess).
fn pc_session_language(configured: &str) -> String {
    let set = configured.trim();
    if !set.is_empty() && !set.eq_ignore_ascii_case("auto") {
        return set.to_string();
    }
    if let Ok(forced) = std::env::var("DIMMY_PC_LANG") {
        let forced = forced.trim().to_lowercase();
        return if forced == "auto" {
            String::new()
        } else {
            forced
        };
    }
    #[cfg(target_os = "windows")]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetUserDefaultLocaleName(buf: *mut u16, len: i32) -> i32;
        }
        let mut buf = [0u16; 85]; // LOCALE_NAME_MAX_LENGTH
        let n = unsafe { GetUserDefaultLocaleName(buf.as_mut_ptr(), buf.len() as i32) };
        if n > 1 {
            let locale = String::from_utf16_lossy(&buf[..n as usize - 1]).to_lowercase();
            let lang = locale.split('-').next().unwrap_or("");
            if matches!(lang, "it" | "en") {
                return lang.to_string();
            }
        }
    }
    String::new()
}

/// 1 when the local PC-command router model is on disk, 0 when not, -1 when
/// this build has no local router (Claude only).
#[no_mangle]
pub extern "C" fn dimmy_pc_router_status() -> c_int {
    #[cfg(feature = "pc-router")]
    {
        crate::pc_router::model_present() as c_int
    }
    #[cfg(not(feature = "pc-router"))]
    {
        -1
    }
}

/// Choose the local router's encoder: "e5-small" (default), "e5-base",
/// "bge-m3". A change unloads the router; the host then checks
/// `dimmy_pc_router_status`, downloads if needed, and warms it. 1 = accepted,
/// 0 = unknown id, -1 = this build has no local router.
///
/// # Safety
/// `id_ptr` must be a valid null-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_pc_router_select(id_ptr: *const c_char) -> c_int {
    if id_ptr.is_null() {
        return 0;
    }
    #[cfg(feature = "pc-router")]
    {
        let Ok(id) = CStr::from_ptr(id_ptr).to_str() else {
            return 0;
        };
        crate::pc_router::select(id) as c_int
    }
    #[cfg(not(feature = "pc-router"))]
    {
        -1
    }
}

/// Load the local PC-command router in the background (~3 s, once). The host
/// calls it at startup when PC commands are on, and when they are turned on.
#[no_mangle]
pub extern "C" fn dimmy_pc_router_warm() {
    #[cfg(feature = "pc-router")]
    crate::pc_router::warm();
}

/// 1 when this encoder ("e5-small", "e5-base", "bge-m3") is on disk, 0 when
/// not or unknown, -1 when this build has no local router. Downloads go
/// through the download center as `pc-router:<encoder>`.
///
/// # Safety
/// `id_ptr` must be a valid null-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_pc_router_model_present(id_ptr: *const c_char) -> c_int {
    if id_ptr.is_null() {
        return 0;
    }
    #[cfg(feature = "pc-router")]
    {
        let Ok(id) = CStr::from_ptr(id_ptr).to_str() else {
            return 0;
        };
        crate::pc_router::find(id).is_some_and(crate::pc_router::spec_present) as c_int
    }
    #[cfg(not(feature = "pc-router"))]
    {
        -1
    }
}

/// Download size of one encoder in MB, 0 when unknown or not in this build.
///
/// # Safety
/// `id_ptr` must be a valid null-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_pc_router_size_mb(id_ptr: *const c_char) -> c_int {
    if id_ptr.is_null() {
        return 0;
    }
    #[cfg(feature = "pc-router")]
    {
        let Ok(id) = CStr::from_ptr(id_ptr).to_str() else {
            return 0;
        };
        crate::pc_router::find(id).map_or(0, |m| m.size_mb as c_int)
    }
    #[cfg(not(feature = "pc-router"))]
    {
        0
    }
}

/// Execute shortcut pressed: start the Claude CLI and read the Start menu
/// while the user is still talking. Returns at once.
#[no_mangle]
pub extern "C" fn dimmy_pc_prepare() {
    crate::pc_control::prepare(&pc_planner_model());
    pc_fast_prewarm();
}

/// Turn a spoken command into PC actions and run them (experiment).
/// Writes a JSON outcome `{ok, said, paste, engine, help, plan_ms, act_ms, error}`;
/// the host shows `said` on the pill, pastes `paste` and shows `help` when present.
/// Returns the JSON length, or -1 on a null/invalid argument.
///
/// # Safety
/// `text_ptr` must be a valid null-terminated UTF-8 C string and `out_buf`
/// must point to `buf_len` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_pc_execute(
    text_ptr: *const c_char,
    out_buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if text_ptr.is_null() || out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    let Ok(text) = CStr::from_ptr(text_ptr).to_str() else {
        return -1;
    };
    let text = text.to_string();
    // Commands already ran while the user talked: only the words after the
    // last one are left. Running the whole transcript would repeat them.
    #[cfg(feature = "pc-router")]
    let text = match crate::pc_router::session_rest() {
        None => text,
        Some(rest) if rest.trim().is_empty() => {
            crate::pc_router::shadow_finish(None);
            let out = crate::pc_control::Outcome {
                ok: true,
                engine: "live".into(),
                said: "Sessione chiusa".into(),
                ..Default::default()
            };
            log("[PcControl] engine=live: the session ran its commands, nothing is left");
            let json = serde_json::to_string(&out).unwrap_or_default();
            return write_to_buf(&json, out_buf, buf_len);
        }
        Some(rest) => {
            log(&format!(
                "[PcControl] session: the stop runs the {} words left",
                rest.split_whitespace().count()
            ));
            rest
        }
    };
    let (out, _plan) = pc_execute_text(&text, true);
    #[cfg(feature = "pc-router")]
    crate::pc_router::shadow_finish(_plan.as_ref());
    let json = serde_json::to_string(&out).unwrap_or_default();
    write_to_buf(&json, out_buf, buf_len)
}

/// One spoken command, start to end: "cosa posso dire?", a command of the
/// app in front, the local router, then Claude (only when `allow_claude`).
/// Returns the outcome and the plan that ran, if any.
pub(crate) fn pc_execute_text(
    text: &str,
    allow_claude: bool,
) -> (crate::pc_control::Outcome, Option<crate::pc_control::Plan>) {
    let mut out = crate::pc_control::Outcome {
        engine: "claude".into(),
        ..Default::default()
    };
    let t0 = std::time::Instant::now();
    if crate::pc_help::is_here_request(text) {
        out.ok = true;
        out.engine = "help".into();
        out.said = "Ecco i comandi di questa finestra".into();
        out.help = Some(crate::pc_help::here_now());
        out.plan_ms = t0.elapsed().as_millis() as u64;
        log("[PcControl] engine=help: listed the commands of the window in front");
        return (out, None);
    }
    if crate::pc_help::is_help_request(text) {
        out.ok = true;
        out.engine = "help".into();
        out.said = "Ecco cosa puoi dire".into();
        out.help = Some(crate::pc_help::help_now());
        out.plan_ms = t0.elapsed().as_millis() as u64;
        log("[PcControl] engine=help: listed what can be said");
        return (out, None);
    }
    // DIMMY_PC_ENGINE: "auto" (default: local router, Claude when unsure),
    // "e5" (local only), "claude" (Claude only).
    let engine = std::env::var("DIMMY_PC_ENGINE").unwrap_or_else(|_| "auto".into());
    // What needs no model comes first, in the order a wrong guess costs
    // least: a basic command (its every word is accounted for), then
    // something the screen shows ("il primo video", a title read aloud).
    #[cfg(feature = "pc-router")]
    let sure = if engine == "claude" {
        None
    } else {
        crate::pc_router::basic(text, &crate::pc_control::known_names()).map(|p| (p, "e5"))
    };
    #[cfg(not(feature = "pc-router"))]
    let sure: Option<(crate::pc_control::Plan, &str)> = None;
    let sure = sure.or_else(|| {
        let (step, label) = crate::pc_appcmds::point(text)?;
        let plan = crate::pc_control::Plan {
            say: format!("Apro \"{label}\""),
            steps: vec![step],
        };
        Some((plan, "screen"))
    });
    if let Some((plan, by)) = sure {
        out.engine = by.into();
        out.said = plan.say.clone();
        out.plan_ms = t0.elapsed().as_millis() as u64;
        let t1 = std::time::Instant::now();
        match crate::pc_control::run(&plan) {
            Ok(paste) => {
                out.ok = true;
                out.paste = paste;
            }
            Err(e) => out.error = Some(crate::truncate_utf8(&e, 200).to_string()),
        }
        out.act_ms = t1.elapsed().as_millis() as u64;
        log(&format!(
            "[PcControl] engine={by} {} ok={} plan_ms={} act_ms={} error={:?}",
            crate::pc_control::kinds(&plan.steps),
            out.ok,
            out.plan_ms,
            out.act_ms,
            out.error
        ));
        crate::pc_control::remember(text, if out.ok { &out.said } else { "not done" });
        return (out, Some(plan));
    }
    // A command the app in front offers, named clearly.
    match crate::pc_appcmds::best(text) {
        crate::pc_appcmds::Match::Run(cmd) => {
            out.engine = "app".into();
            out.said = format!("{} ({})", cmd.name, cmd.label);
            let t1 = std::time::Instant::now();
            let plan = crate::pc_control::Plan {
                say: out.said.clone(),
                steps: vec![crate::pc_control::Step::AppCommand {
                    label: cmd.label.clone(),
                }],
            };
            match crate::pc_control::run(&plan) {
                Ok(_) => out.ok = true,
                Err(e) => out.error = Some(crate::truncate_utf8(&e, 200).to_string()),
            }
            out.plan_ms = t0.elapsed().as_millis() as u64;
            out.act_ms = t1.elapsed().as_millis() as u64;
            log(&format!(
                "[PcControl] engine=app \"{}\" ok={} error={:?}",
                cmd.label, out.ok, out.error
            ));
            if out.ok {
                crate::pc_control::remember(text, &format!("clicked \"{}\"", cmd.name));
            }
            return (out, Some(plan));
        }
        crate::pc_appcmds::Match::Refused(cmd) => {
            out.engine = "app".into();
            out.error = Some(format!(
                "\"{}\" è un comando delicato: non lo eseguo a voce",
                cmd.name
            ));
            log(&format!(
                "[PcControl] engine=app refused risky \"{}\"",
                cmd.label
            ));
            return (out, None);
        }
        crate::pc_appcmds::Match::None => {}
    }
    #[cfg(feature = "pc-router")]
    let local: Option<crate::pc_control::Plan> = if engine == "claude" {
        None
    } else {
        let (plan, detail) = crate::pc_router::route(text, &crate::pc_control::known_names());
        out.router = Some(detail);
        plan
    };
    #[cfg(not(feature = "pc-router"))]
    let local: Option<crate::pc_control::Plan> = None;
    // "cerca su YouTube", then only the words: the session knows the site.
    let local = local.or_else(|| crate::pc_control::search_in_context(text));
    let planned = match local {
        Some(plan) => Ok((plan, "e5")),
        None if engine == "e5" || !allow_claude => Err(format!(
            "non ho capito ({})",
            out.router.clone().unwrap_or_default()
        )),
        None => crate::pc_control::plan_with_llm(text, &pc_planner_model(), pc_fast_plan),
    };
    let mut ran = None;
    match planned {
        Ok((plan, by)) => {
            out.engine = by.into();
            out.plan_ms = t0.elapsed().as_millis() as u64;
            out.said = plan.say.clone();
            let t1 = std::time::Instant::now();
            match crate::pc_control::run(&plan) {
                Ok(paste) => {
                    out.ok = !plan.steps.is_empty();
                    out.paste = paste;
                }
                Err(e) => out.error = Some(crate::truncate_utf8(&e, 200).to_string()),
            }
            out.act_ms = t1.elapsed().as_millis() as u64;
            ran = Some(plan);
        }
        Err(e) => {
            out.plan_ms = t0.elapsed().as_millis() as u64;
            out.error = Some(crate::truncate_utf8(&e, 200).to_string());
        }
    }
    log(&format!(
        "[PcControl] engine={} router={:?} ok={} plan_ms={} act_ms={} error={:?}",
        out.engine, out.router, out.ok, out.plan_ms, out.act_ms, out.error
    ));
    crate::pc_control::remember(text, if out.ok { &out.said } else { "not done" });
    (out, ran)
}

/// Set (or clear) the optional meeting start/stop shortcut. Mirrors
/// `dimmy_hotkey_set_command`: a null/empty/unparseable combo DISABLES it.
/// The host treats its `hotkey` event (`binding: "meeting"`) as a
/// TOGGLE — start the meeting if idle, stop it if a meeting is recording.
///
/// # Safety
/// `combo_ptr` must be null or a valid null-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_hotkey_set_meeting(combo_ptr: *const c_char) {
    if combo_ptr.is_null() {
        crate::hotkey::set_meeting_shortcut("");
        crate::log("[Hotkey] set_meeting_shortcut(disabled)");
        return;
    }
    if let Ok(combo) = CStr::from_ptr(combo_ptr).to_str() {
        crate::hotkey::set_meeting_shortcut(combo);
        crate::log(&format!("[Hotkey] set_meeting_shortcut(\"{}\")", combo));
    }
}

/// Returns 1 if the two combos conflict (one is a subset of the other, so
/// pressing one would also trigger the other), else 0. Used by the host to
/// reject a command hotkey that collides with the dictation / dictionary
/// hotkey before binding it. A null/empty (disabled) combo never conflicts.
///
/// # Safety
/// `a` and `b` must each be null or a valid null-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_hotkey_combos_conflict(a: *const c_char, b: *const c_char) -> c_int {
    let sa = if a.is_null() {
        String::new()
    } else {
        CStr::from_ptr(a).to_string_lossy().into_owned()
    };
    let sb = if b.is_null() {
        String::new()
    } else {
        CStr::from_ptr(b).to_string_lossy().into_owned()
    };
    if crate::hotkey::combos_conflict(&sa, &sb) {
        1
    } else {
        0
    }
}

/// Snapshot the foreground app at hotkey-down. Called by the platform layer
/// (C# / Swift / GTK) before recording begins; the LLM post-process step
/// reads this snapshot when applying `app_rules`. Pass empty/null strings
/// for fields that don't apply on the current OS.
///
/// JSON payload format:
///   `{"process_name": "slack.exe", "bundle_id": "", "wm_class": ""}`
///
/// Returns 0 on success, non-zero on parse error.
///
/// # Safety
/// `json_ptr` must be a valid null-terminated UTF-8 C string, or null.
#[no_mangle]
pub unsafe extern "C" fn dimmy_set_app_context(json_ptr: *const c_char) -> c_int {
    if json_ptr.is_null() {
        return 1;
    }
    let json_str = match CStr::from_ptr(json_ptr).to_str() {
        Ok(s) => s,
        Err(_) => return 2,
    };
    let v: serde_json::Value = match serde_json::from_str(json_str) {
        Ok(v) => v,
        Err(_) => return 3,
    };
    let ctx = crate::app_rules::AppContext {
        process_name: v["process_name"].as_str().unwrap_or("").to_string(),
        bundle_id: v["bundle_id"].as_str().unwrap_or("").to_string(),
        wm_class: v["wm_class"].as_str().unwrap_or("").to_string(),
    };
    let st = match GLOBAL_STATE.get() {
        Some(s) => s,
        None => return 4,
    };
    if let Ok(mut slot) = st.current_app_context.lock() {
        *slot = ctx;
    }
    0
}

/// Clear the foreground-app snapshot. Called after transcription completes
/// so a stale snapshot can't bleed into the next recording.
///
/// # Safety
/// Safe to call from any thread once `dimmy_init` has run.
#[no_mangle]
pub unsafe extern "C" fn dimmy_clear_app_context() {
    if let Some(st) = GLOBAL_STATE.get() {
        if let Ok(mut slot) = st.current_app_context.lock() {
            *slot = crate::app_rules::AppContext::default();
        }
    }
}

/// Decode any audio file we might have on disk to (mono f32, rate).
///
/// WAV goes through hound and everything else through Symphonia,
/// because Symphonia is compiled WITHOUT the wav/pcm features (see
/// core/Cargo.toml) and answers `unsupported codec` for a plain WAV.
/// Anything reading a meeting's audio must dispatch this way (production
/// code does it through `file_stream::FileAudioStream::open`, which
/// streams; this whole-file form is kept for tests): a recorded meeting
/// keeps ogg tracks, but one imported from a file stores `audio.wav`, so
/// a Symphonia-only caller works on some meetings and silently fails on
/// the others. That is what happened to
/// language detection — measured 2026-09-10, `[LangDetect] cannot
/// decode audio: unsupported codec` on every file-derived meeting, and
/// the recap then fell back to the generic "follow the transcript's
/// language" wording that a 4B model ignores. Half-English recaps.
#[cfg(test)]
pub(crate) fn decode_audio_any(path: &str) -> Result<(Vec<f32>, u32), String> {
    if path.to_ascii_lowercase().ends_with(".wav") {
        decode_wav_via_hound(path)
    } else {
        decode_via_symphonia(path)
    }
}

/// Decode a WAV file via `hound` to (mono f32, sample_rate). Kept on
/// hound (not Symphonia) because the file-load tests + every recorded-
/// from-Dimmy artefact are WAV — no need to pay Symphonia's per-call
/// cost on the most common path.
pub(crate) fn decode_wav_via_hound(path: &str) -> Result<(Vec<f32>, u32), String> {
    let mut reader = hound::WavReader::open(path).map_err(|e| format!("open: {e}"))?;
    let spec = reader.spec();
    if spec.sample_rate == 0 || spec.channels == 0 {
        return Err("invalid WAV header (sample_rate or channels = 0)".into());
    }
    let raw_samples: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Int => {
            let bits = spec.bits_per_sample as i32;
            if bits <= 0 {
                return Err(format!("invalid bits_per_sample {bits}"));
            }
            let scale = (1i64 << (bits - 1)) as f32;
            reader
                .samples::<i32>()
                .filter_map(|s| s.ok())
                .map(|s| s as f32 / scale)
                .collect()
        }
        hound::SampleFormat::Float => reader.samples::<f32>().filter_map(|s| s.ok()).collect(),
    };
    if raw_samples.is_empty() {
        return Err("WAV decoded to zero samples".into());
    }
    let mono: Vec<f32> = if spec.channels == 1 {
        raw_samples
    } else {
        let ch = spec.channels as usize;
        raw_samples
            .chunks_exact(ch)
            .map(|frame| frame.iter().sum::<f32>() / ch as f32)
            .collect()
    };
    Ok((mono, spec.sample_rate))
}

/// Decode m4a / mp3 / aac / alac / flac / ogg / vorbis via Symphonia
/// to (mono f32, sample_rate). Symphonia is pure Rust + no native deps;
/// codec features picked in `core/Cargo.toml`. Multi-track files: pick
/// the first decodable audio track; this matches what users expect
/// from a Voice Memo / podcast export.
///
/// `pub` only so the offline measurement bins can read the Ogg meeting
/// tracks. Those recordings are the ONLY silence-heavy material we have:
/// `audio_debug` stores dictations, which are almost all speech, so a gate
/// measured on them alone never sees the case the gate exists for.
pub fn decode_via_symphonia(path: &str) -> Result<(Vec<f32>, u32), String> {
    use symphonia::core::audio::SampleBuffer;
    use symphonia::core::codecs::{DecoderOptions, CODEC_TYPE_NULL};
    use symphonia::core::errors::Error as SymphoniaError;
    use symphonia::core::formats::FormatOptions;
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::MetadataOptions;
    use symphonia::core::probe::Hint;

    let file = std::fs::File::open(path).map_err(|e| format!("open: {e}"))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = std::path::Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
    {
        hint.with_extension(ext);
    }
    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions {
                enable_gapless: true,
                ..Default::default()
            },
            &MetadataOptions::default(),
        )
        .map_err(|e| format!("probe: {e}"))?;
    let mut format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or_else(|| "no decodable audio track".to_string())?;
    let track_id = track.id;
    let sample_rate = track
        .codec_params
        .sample_rate
        .ok_or_else(|| "missing sample rate in codec params".to_string())?;
    // The header's channel count is only a fallback: an AAC m4a usually
    // leaves it out, and assuming 1 read stereo as mono samples (twice the
    // length, half speed). The decoded buffers carry the real count.
    let mut channels = track
        .codec_params
        .channels
        .map(|c| c.count())
        .unwrap_or(1)
        .max(1);
    let mut decoder = crate::file_stream::codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|e| format!("decoder: {e}"))?;
    let mut interleaved: Vec<f32> = Vec::new();
    let mut sample_buf: Option<SampleBuffer<f32>> = None;
    let mut consecutive_packet_errs: u32 = 0;
    loop {
        let packet = match format.next_packet() {
            Ok(p) => {
                consecutive_packet_errs = 0;
                p
            }
            // End-of-stream surfaces as IoError(UnexpectedEof) in
            // symphonia 0.5 — treat as normal termination.
            Err(SymphoniaError::IoError(_)) => break,
            Err(SymphoniaError::ResetRequired) => break,
            // Permissive: return whatever we decoded so far. Returning Err
            // here used to lose ALL successfully decoded peaks just because
            // the stream's tail was malformed — surfaced on Win as
            // `f39aceff` (and other meetings) showing a single-band
            // waveform instead of dual. Partial peaks > empty peaks.
            // Burned 2026-05-30.
            Err(SymphoniaError::DecodeError(_)) => {
                consecutive_packet_errs += 1;
                if consecutive_packet_errs > 64 {
                    break;
                }
                continue;
            }
            Err(_) => break,
        };
        if packet.track_id() != track_id {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(audio_buf) => {
                if sample_buf.is_none() {
                    let spec = *audio_buf.spec();
                    channels = spec.channels.count().max(1);
                    let duration = audio_buf.capacity() as u64;
                    sample_buf = Some(SampleBuffer::<f32>::new(duration, spec));
                }
                if let Some(buf) = &mut sample_buf {
                    buf.copy_interleaved_ref(audio_buf);
                    interleaved.extend_from_slice(buf.samples());
                }
            }
            // Single-packet decode errors are recoverable on most codecs;
            // resync on the next packet rather than aborting.
            Err(SymphoniaError::DecodeError(_)) => continue,
            // ResetRequired during decode (rare): stop cleanly with the
            // samples we've accumulated so far.
            Err(SymphoniaError::ResetRequired) => break,
            Err(SymphoniaError::IoError(_)) => break,
            // Any other decoder error (Unsupported / Limit / Seek) — skip
            // this packet and continue. Partial peaks > nothing.
            Err(_) => continue,
        }
    }
    if interleaved.is_empty() {
        return Err("symphonia produced 0 samples".into());
    }
    let mono: Vec<f32> = if channels == 1 {
        interleaved
    } else {
        interleaved
            .chunks_exact(channels)
            .map(|frame| frame.iter().sum::<f32>() / channels as f32)
            .collect()
    };
    Ok((mono, sample_rate))
}

/// Streaming peak-envelope computation for the waveform. Unlike
/// `decode_via_symphonia`, this NEVER materialises the full decoded track:
/// it folds each decoded packet into a fine fixed-resolution envelope
/// (`ENV_FRAMES` mono frames per cell) and discards the samples, then
/// re-buckets the envelope down to `buckets` peaks. Memory is bounded to one
/// packet plus the envelope (~0.7 MB for a 60-min meeting) regardless of
/// length.
///
/// WHY: a full-track decode of a long meeting materialised the whole
/// interleaved PCM in a doubling `Vec<f32>` — ~1.4 GB for 60 min stereo, with
/// a ~4 GB transient on the final realloc. Under memory pressure (GPU +
/// models + MediaPlayer opening the same file) that allocation aborts the
/// whole process (`handle_alloc_error` → fastfail 7). Burned 2026-06-24
/// opening a 60-min meeting in the Done view.
///
/// Returns the per-bucket peaks (each clamped to `[0, 1]`, NaN-guarded) and
/// the track duration in seconds.
/// Peaks for a WAV in one streamed pass: `buckets` equal slices of
/// `total / buckets` frames, the absolute peak of each, capped at 1.0. The
/// same buckets the whole-file pass computed. None when nothing decodes.
fn wav_peaks_streaming(path: &str, buckets: usize) -> Option<(Vec<f32>, f64)> {
    assert!(buckets > 0, "wav_peaks_streaming: buckets must be positive");
    let pass = |total: usize| -> Option<(Vec<f32>, usize, u32)> {
        let mut stream = crate::file_stream::FileAudioStream::open(path).ok()?;
        let rate = stream.sample_rate;
        let frames_per_bucket = (total / buckets).max(1);
        let mut peaks = vec![0.0f32; buckets];
        let mut i = 0usize;
        let mut block: Vec<f32> = Vec::with_capacity(16_384);
        loop {
            block.clear();
            if !stream.read_block(&mut block) {
                break;
            }
            for &s in &block {
                let b = i / frames_per_bucket;
                if b < buckets && s.abs() > peaks[b] {
                    peaks[b] = s.abs();
                }
                i += 1;
            }
        }
        for p in peaks.iter_mut() {
            *p = p.min(1.0);
        }
        Some((peaks, i, rate))
    };
    let declared = crate::file_stream::FileAudioStream::open(path)
        .ok()?
        .total_frames
        .unwrap_or(0) as usize;
    let (mut peaks, mut decoded, mut rate) = pass(declared.max(1))?;
    if decoded == 0 || rate == 0 {
        return None;
    }
    if decoded != declared {
        (peaks, decoded, rate) = pass(decoded)?;
    }
    Some((peaks, decoded as f64 / rate as f64))
}

fn compute_peaks_streaming(path: &str, buckets: usize) -> Result<(Vec<f32>, f64), String> {
    use symphonia::core::audio::SampleBuffer;
    use symphonia::core::codecs::{DecoderOptions, CODEC_TYPE_NULL};
    use symphonia::core::errors::Error as SymphoniaError;
    use symphonia::core::formats::FormatOptions;
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::MetadataOptions;
    use symphonia::core::probe::Hint;

    assert!(buckets > 0, "compute_peaks_streaming: buckets must be > 0");

    // One envelope cell per this many mono frames. Far finer than the bucket
    // grid (a 60-min file is ~169k cells vs ~400 buckets) so the re-bucketed
    // result is visually identical to a per-sample bucket max, while memory
    // stays ~0.7 MB.
    const ENV_FRAMES: usize = 1024;

    let file = std::fs::File::open(path).map_err(|e| format!("open: {e}"))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = std::path::Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
    {
        hint.with_extension(ext);
    }
    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions {
                enable_gapless: true,
                ..Default::default()
            },
            &MetadataOptions::default(),
        )
        .map_err(|e| format!("probe: {e}"))?;
    let mut format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or_else(|| "no decodable audio track".to_string())?;
    let track_id = track.id;
    let sample_rate = track
        .codec_params
        .sample_rate
        .ok_or_else(|| "missing sample rate in codec params".to_string())?;
    // Fallback only: the decoded buffers carry the real count (an AAC m4a
    // usually declares none, and 1 would read stereo at twice its length).
    let mut channels = track
        .codec_params
        .channels
        .map(|c| c.count())
        .unwrap_or(1)
        .max(1);
    let mut decoder = crate::file_stream::codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|e| format!("decoder: {e}"))?;

    let mut envelope: Vec<f32> = Vec::new();
    let mut cell_max: f32 = 0.0;
    let mut frames_in_cell: usize = 0;
    let mut total_frames: u64 = 0;
    let mut sample_buf: Option<SampleBuffer<f32>> = None;
    let mut consecutive_packet_errs: u32 = 0;
    loop {
        let packet = match format.next_packet() {
            Ok(p) => {
                consecutive_packet_errs = 0;
                p
            }
            Err(SymphoniaError::IoError(_)) => break,
            Err(SymphoniaError::ResetRequired) => break,
            Err(SymphoniaError::DecodeError(_)) => {
                consecutive_packet_errs += 1;
                if consecutive_packet_errs > 64 {
                    break;
                }
                continue;
            }
            Err(_) => break,
        };
        if packet.track_id() != track_id {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(audio_buf) => {
                if sample_buf.is_none() {
                    let spec = *audio_buf.spec();
                    channels = spec.channels.count().max(1);
                    let duration = audio_buf.capacity() as u64;
                    sample_buf = Some(SampleBuffer::<f32>::new(duration, spec));
                }
                if let Some(buf) = &mut sample_buf {
                    buf.copy_interleaved_ref(audio_buf);
                    for frame in buf.samples().chunks_exact(channels) {
                        let acc: f32 = frame.iter().sum();
                        let mono = acc / channels as f32;
                        let a = if mono.is_finite() { mono.abs() } else { 0.0 };
                        if a > cell_max {
                            cell_max = a;
                        }
                        frames_in_cell += 1;
                        total_frames += 1;
                        if frames_in_cell == ENV_FRAMES {
                            envelope.push(cell_max);
                            cell_max = 0.0;
                            frames_in_cell = 0;
                        }
                    }
                }
            }
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(SymphoniaError::ResetRequired) => break,
            Err(SymphoniaError::IoError(_)) => break,
            Err(_) => continue,
        }
    }
    if frames_in_cell > 0 {
        envelope.push(cell_max);
    }
    if total_frames == 0 || envelope.is_empty() {
        return Err("symphonia produced 0 samples".into());
    }

    let peaks = rebucket_envelope(&envelope, buckets);
    let duration_secs = total_frames as f64 / sample_rate as f64;
    Ok((peaks, duration_secs))
}

/// Re-bucket a fine peak envelope down to exactly `buckets` peaks: each
/// bucket spans an equal slice of the envelope and takes the max cell in
/// that slice. Every cell is already a non-negative magnitude; the result
/// is clamped to `[0, 1]`. Pulled out of `compute_peaks_streaming` so the
/// index math (the off-by-one-prone part) is unit-testable without a decode.
fn rebucket_envelope(envelope: &[f32], buckets: usize) -> Vec<f32> {
    assert!(buckets > 0, "rebucket_envelope: buckets must be > 0");
    let cells = envelope.len();
    let mut peaks: Vec<f32> = Vec::with_capacity(buckets);
    if cells == 0 {
        peaks.resize(buckets, 0.0);
        return peaks;
    }
    for b in 0..buckets {
        let start = (b * cells / buckets).min(cells - 1);
        let end = ((b + 1) * cells / buckets).max(start + 1).min(cells);
        let mut peak: f32 = 0.0;
        for &c in &envelope[start..end] {
            if c > peak {
                peak = c;
            }
        }
        peaks.push(peak.min(1.0));
    }
    assert_eq!(peaks.len(), buckets, "peaks length must equal bucket count");
    peaks
}

/// Decode any audio file the loader supports (WAV via hound, m4a /
/// mp3 / aac / flac / ogg via Symphonia) and write it as a real
/// mono int16 WAV at the source's native sample rate. Used by the
/// file-load → meeting bridge so downstream consumers that hardcode
/// "audio.wav" (waveform reader, media player, duration probe) keep
/// working without per-format branches.
///
/// Returns the destination file size on success, or:
/// - -1 invalid args (null pointer / bad UTF-8)
/// - -2 decode failure
/// - -3 WAV write failure
///
/// # Safety
/// Both pointers must be valid null-terminated UTF-8 C strings.
#[no_mangle]
pub unsafe extern "C" fn dimmy_decode_audio_to_wav(
    src_ptr: *const c_char,
    dst_ptr: *const c_char,
) -> c_int {
    if src_ptr.is_null() || dst_ptr.is_null() {
        return -1;
    }
    let src = match CStr::from_ptr(src_ptr).to_str() {
        Ok(s) => s,
        Err(_) => return -1,
    };
    let dst = match CStr::from_ptr(dst_ptr).to_str() {
        Ok(s) => s,
        Err(_) => return -1,
    };
    // Streamed block by block: a 4-hour file is ~1.4 GB of WAV, and it
    // never sits in memory (file_stream.rs).
    let mut stream = match crate::file_stream::FileAudioStream::open(src) {
        Ok(s) => s,
        Err(e) => {
            log(&format!("[DecodeToWav] decode failed: {}", e));
            crate::telemetry::report(
                crate::telemetry::Subsystem::FileLoad,
                "decode_failed",
                "",
                &e.to_string(),
            );
            return -2;
        }
    };
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: stream.sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer: Option<hound::WavWriter<std::io::BufWriter<std::fs::File>>> = None;
    let mut block: Vec<f32> = Vec::with_capacity(16_384);
    loop {
        block.clear();
        if !stream.read_block(&mut block) {
            break;
        }
        // Created on the first samples, so an undecodable file leaves no
        // empty WAV behind.
        if writer.is_none() {
            writer = match hound::WavWriter::create(dst, spec) {
                Ok(w) => Some(w),
                Err(e) => {
                    log(&format!("[DecodeToWav] hound create {}: {}", dst, e));
                    return -3;
                }
            };
        }
        let w = writer.as_mut().expect("writer created above");
        for &s in &block {
            let clamped = s.clamp(-1.0, 1.0);
            let i = (clamped * i16::MAX as f32) as i16;
            if w.write_sample(i).is_err() {
                return -3;
            }
        }
    }
    let Some(writer) = writer else {
        log("[DecodeToWav] decoded to zero samples");
        return -2;
    };
    if writer.finalize().is_err() {
        return -3;
    }
    // The size is the success value: saturate rather than wrap past 2 GB
    // (a 48 kHz file longer than ~6 h).
    std::fs::metadata(dst)
        .map(|m| m.len().min(c_int::MAX as u64) as c_int)
        .unwrap_or(0)
}

/// Compute a waveform-peak summary from any audio file the loader
/// can decode (WAV via hound, m4a / mp3 / aac / flac / ogg via
/// Symphonia). Mirrors the role of the C#-side `WavPeaks.ReadPeaks`,
/// but reuses the multi-format Rust decoder so the host UI gets
/// peaks for every format `dimmy_transcribe_file` accepts.
///
/// Output JSON: `{"peaks":[f32; bucket_count], "duration_secs": f64}`
/// where peaks are in [0..1] (absolute peak per bucket, mono after
/// downmix).
///
/// Returns the number of bytes written (excluding null terminator),
/// or:
/// - -1 invalid args (null pointer / bad UTF-8 / `bucket_count <= 0`
///   / `buf_len <= 0`)
/// - -2 decode failure (unsupported codec, unreadable file, empty)
/// - -3 output buffer too small for the JSON (caller should retry
///   with a larger buffer; the host's "no waveform" fallback applies)
///
/// # Safety
/// `path_ptr` must be a valid null-terminated UTF-8 C string and
/// `out_buf` a valid writable buffer of `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_compute_audio_peaks(
    path_ptr: *const c_char,
    bucket_count: c_int,
    out_buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if path_ptr.is_null() || out_buf.is_null() || bucket_count <= 0 || buf_len <= 0 {
        return -1;
    }
    let path = match CStr::from_ptr(path_ptr).to_str() {
        Ok(s) => s,
        Err(_) => return -1,
    };
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let buckets = bucket_count as usize;
    let (peaks, duration_secs): (Vec<f32>, f64) = if ext == "wav" {
        // WAV: streamed through the same reader as file load, so a 4-hour
        // WAV costs one block, not 2.8 GB. The bucket width needs the length
        // up front: the header gives it, and when the header is wrong (a WAV
        // cut short by a crash) a second pass uses the real count.
        match wav_peaks_streaming(path, buckets) {
            Some(v) => v,
            None => return -2,
        }
    } else {
        // Compressed (ogg/m4a/mp3/flac): stream the decode into a bounded
        // peak envelope. A full-track decode of a 60-min meeting OOM-aborted
        // the process (fastfail 7). Burned 2026-06-24.
        match compute_peaks_streaming(path, buckets) {
            Ok(v) => v,
            Err(_) => return -2,
        }
    };
    // Manual JSON build with capped precision. `serde_json` would
    // serialise f32 values through their f64 promotion and emit the
    // full mantissa (~22 chars for `0.00005151328514330089`); 200
    // buckets of those overflow the C# host's 4 KB fixed buffer →
    // dimmy_compute_audio_peaks returns -3 and the host silently
    // falls back to "no waveform". Cap at 5 decimals (≈3 px @ 1000 px
    // canvas — well below the visual resolution of a waveform render)
    // so each peak is at most 7 chars ("0.12345"), making the payload
    // size deterministic in `bucket_count` and the buffer-sizing
    // heuristic safe. Burned 2026-05-30 on mic-mostly-silent meetings
    // (`8d490f65`, `f39aceff`, `bc8750d6`).
    let mut payload = String::with_capacity(64 + buckets * 10);
    payload.push_str(&format!(
        "{{\"duration_secs\":{duration_secs:.3},\"peaks\":["
    ));
    for (i, p) in peaks.iter().enumerate() {
        if i > 0 {
            payload.push(',');
        }
        payload.push_str(&format!("{p:.5}"));
    }
    payload.push_str("]}");
    let bytes = payload.as_bytes();
    if bytes.len() + 1 > buf_len as usize {
        return -3;
    }
    let dst = std::slice::from_raw_parts_mut(out_buf as *mut u8, buf_len as usize);
    dst[..bytes.len()].copy_from_slice(bytes);
    dst[bytes.len()] = 0;
    bytes.len() as c_int
}
/// Synchronously transcribe an audio file using the active local STT
/// backend (whisper.cpp or Parakeet, per `local_stt_backend`). Cloud
/// transcription via this entry point is unimplemented for now —
/// callers that need cloud should use the recording flow.
///
/// Supported containers / codecs:
/// - **WAV** (16/24/32-bit int, 32-bit float) — via hound, fast path.
/// - **m4a / mp4 / aac** (ISO BMFF container with AAC or ALAC) — via Symphonia.
/// - **mp3, flac, ogg/vorbis** — via Symphonia.
///
/// The file is decoded in-process, downmixed to mono, run through the
/// file-load preprocess pipeline (highpass only — AGC would corrupt
/// long files, see CLAUDE.md AUDIO-001), and routed to the configured
/// local backend. The resulting transcript is also written to the
/// history database with audio_path linking back to the source file
/// (so the user can replay it from the History UI).
///
/// Returns the transcript length on success (bytes written, excluding
/// the null terminator), or one of:
/// - -1 invalid args (null pointer / bad UTF-8 / null buffer)
/// - -2 file open / decode failure
/// - -3 VAD removed all audio (input was effectively silent)
/// - -4 cloud mode requested — not supported here
/// - -5 backend transcribe failed
///
/// # Safety
/// `path_ptr` must be a valid null-terminated UTF-8 C string and
/// `out_buf` a valid writable buffer of `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_transcribe_file(
    path_ptr: *const c_char,
    out_buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if path_ptr.is_null() || out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    let path = match CStr::from_ptr(path_ptr).to_str() {
        Ok(s) => s,
        Err(_) => return -1,
    };
    log(&format!("[FileLoad] streaming '{}'", path));

    // ── Stream: decode → mono → highpass → chunks, one block at a time ──
    // The whole file is never in memory: one decoded packet plus one chunk
    // (see file_stream.rs). Highpass only, no VAD, no AGC: on a long file
    // dagc meets natural silence and emits NaN that corrupts everything after
    // it (CLAUDE.md AUDIO-001; a 95-min WAV lost 97 % of its audio).
    let mut stream = match crate::file_stream::FileAudioStream::open(path) {
        Ok(s) => s,
        Err(e) => {
            log(&format!("[FileLoad] open failed: {}", e));
            crate::telemetry::report(
                crate::telemetry::Subsystem::FileLoad,
                "open_failed",
                "",
                &e.to_string(),
            );
            return -2;
        }
    };
    let sample_rate = stream.sample_rate;
    let declared_secs = stream.total_frames.map(|f| f as f64 / sample_rate as f64);
    log(&format!(
        "[FileLoad] {} Hz, declared length {}",
        sample_rate,
        declared_secs
            .map(|s| format!("{:.1}s", s))
            .unwrap_or_else(|| "unknown".to_string())
    ));
    // Progress comes from the stream: the declared length when the container
    // has one, the bytes read when it does not. chunk_total stays 0 because
    // chunks end at pauses, so their count is only known at the end.
    let emit_progress =
        |processed_secs: f64, stream: &crate::file_stream::FileAudioStream, chunk_index: usize| {
            let frac = stream.progress();
            let total_secs = declared_secs.unwrap_or(if frac > 0.0 {
                processed_secs / frac
            } else {
                0.0
            });
            emit_event(
                "file_transcribe_progress",
                &serde_json::json!({
                    "processed_secs": processed_secs,
                    "total_secs": total_secs,
                    "percent": frac * 100.0,
                    "chunk_index": chunk_index,
                    "chunk_total": 0,
                })
                .to_string(),
            );
        };
    emit_progress(0.0, &stream, 0);

    // ── Route per active backend (local or cloud) ───────────────
    let st = state();
    let stt_mode = st
        .stt_mode
        .lock()
        .map(|m| m.clone())
        .unwrap_or_else(|_| "local".to_string());

    // ── Cloud branch: one request per chunk ───────────────────────
    // Chunks are as long as the provider accepts, cut where
    // transcribe_chunked cuts them. We block on a one-shot tokio runtime
    // because the FFI surface is sync and Velopack-installed apps don't have
    // an ambient runtime running. Empty cloud config (missing key / URL) is a
    // configuration error so the user gets actionable feedback.
    if stt_mode != "local" {
        let api_url = st.api_url.lock().map(|u| u.clone()).unwrap_or_default();
        let api_key_opt = st.api_key.lock().ok().and_then(|g| g.clone());
        let api_key = api_key_opt.unwrap_or_default();
        let model = st.api_model.lock().map(|m| m.clone()).unwrap_or_default();
        let language_cloud = st.language.lock().map(|l| l.clone()).unwrap_or_default();
        let language_cloud = if language_cloud.is_empty() {
            "en".to_string()
        } else {
            language_cloud
        };
        if api_url.is_empty() || api_key.is_empty() || model.is_empty() {
            log("[FileLoad] cloud config incomplete (url/key/model)");
            return -6;
        }
        let provider = crate::provider::Provider::from_url(&api_url);
        let max_chunk_samples = crate::transcribe::cloud_chunk_samples(
            provider.max_file_bytes(),
            sample_rate,
            stream.total_frames,
        );
        let rt = match tokio::runtime::Runtime::new() {
            Ok(r) => r,
            Err(e) => {
                log(&format!("[FileLoad] tokio runtime: {}", e));
                return -7;
            }
        };
        let mut parts: Vec<String> = Vec::new();
        let mut failed: Option<String> = None;
        let mut idx = 0usize;
        let decoded =
            crate::file_stream::for_each_chunk(&mut stream, max_chunk_samples, |chunk, s| {
                idx += 1;
                let end_secs =
                    (chunk.start_sample + chunk.audio.samples.len()) as f64 / sample_rate as f64;
                let payload = match chunk.audio.to_wav_payload() {
                    Ok(p) => p,
                    Err(e) => {
                        failed = Some(format!("chunk {}: {}", idx, e));
                        return false;
                    }
                };
                match rt.block_on(crate::transcribe::transcribe_audio(
                    &api_url,
                    &model,
                    &api_key,
                    &payload.data,
                    &language_cloud,
                    "",
                )) {
                    Ok(t) => {
                        let t = t.trim();
                        if !t.is_empty() {
                            parts.push(t.to_string());
                        }
                    }
                    Err(e) => {
                        failed = Some(format!("chunk {}: {}", idx, e));
                        return false;
                    }
                }
                emit_progress(end_secs, s, idx);
                true
            });
        if let Some(e) = failed {
            log(&format!("[FileLoad] cloud transcribe failed: {}", e));
            crate::telemetry::report(
                crate::telemetry::Subsystem::FileLoad,
                crate::telemetry::sanitize::error_category(&e.to_string(), None),
                "cloud",
                &e.to_string(),
            );
            return -8;
        }
        if decoded == 0 {
            log("[FileLoad] file decoded to zero samples");
            return -2;
        }
        let total_secs = decoded as f64 / sample_rate as f64;
        let text = parts.join(" ");
        if text.trim().is_empty() {
            log("[FileLoad] cloud returned empty transcript");
            return -5;
        }
        if let Ok(guard) = st.history_store.lock() {
            if let Some(ref store) = *guard {
                let _ = store.save(&text, &language_cloud, total_secs);
            }
        }
        // Stats: file load contributes to Total words + Time saved the same
        // way pill dictation does (a 60-min imported WAV vanished from the
        // cumulative counters before 2026-05-15).
        let words = text.split_whitespace().count() as c_int;
        let _ = dimmy_update_stats(words, total_secs);
        return write_to_buf(&text, out_buf, buf_len);
    }

    let backend = st
        .local_stt_backend
        .lock()
        .map(|b| b.clone())
        .unwrap_or_else(|_| "whisper".to_string());
    let backend = effective_local_backend(&backend).to_string();
    // Empty language = auto-detect (whisper `set_detect_language` / cloud
    // provider auto). Do NOT force "en" — it garbles non-English files when
    // the user picks "Auto-detect" in the language combo.
    let language = st.language.lock().map(|l| l.clone()).unwrap_or_default();
    let model = st
        .local_model
        .lock()
        .map(|m| m.clone())
        .unwrap_or_else(|_| "ggml-base-q8_0.bin".to_string());
    // Compose vocab biasing for the file-load chunked-whisper path so
    // imported recordings get the same user_dict / prompt advantage as
    // a live dictation. Parakeet branch ignores it (no boost-words
    // support in our ort wrapper).
    let prompt_base = st.prompt.lock().map(|p| p.clone()).unwrap_or_default();
    let user_dict_snapshot = st.user_dict.lock().map(|d| d.clone()).unwrap_or_default();
    let composed_prompt = crate::compose_stt_prompt(&prompt_base, &user_dict_snapshot);

    // 30-second windows: the models' sweet spot, and a smooth progress bar.
    const CHUNK_MAX_SECS: usize = 30;
    let max_chunk_samples = CHUNK_MAX_SECS * sample_rate as usize;
    log(&format!("[FileLoad] backend={} model={}", backend, model));

    let mut transcript_acc = String::new();
    // Accumulated word timestamps across all chunks, each chunk's local
    // times offset by the chunk's REAL start in the file. Chunks end at
    // pauses, so they are 22.5-30 s long: offsetting by index × 30 s drifted
    // by up to 7.5 s per chunk, tens of minutes into a long file. Vec of
    // `{"word","start","end"}` in JSON value form.
    let mut word_ts_acc: Vec<serde_json::Value> = Vec::new();
    let mut n_chunks = 0usize;
    let decoded = crate::file_stream::for_each_chunk(&mut stream, max_chunk_samples, |c, s| {
        n_chunks += 1;
        let idx = n_chunks;
        let chunk = c.audio;
        let chunk_offset_secs = c.start_sample as f64 / sample_rate as f64;
        let end_secs = chunk_offset_secs + chunk.samples.len() as f64 / sample_rate as f64;
        let result: Result<(String, Option<String>), _> = if backend == "parakeet" {
            crate::transcribe::transcribe_audio_local_parakeet_with_word_ts(&chunk)
                .map(|(t, j)| (t, Some(j)))
        } else if backend == "qwen" {
            // No word timestamps: the model returns text, not alignment.
            crate::transcribe::transcribe_audio_local_qwen(&chunk, &qwen_asr_variant(), &language)
                .map(|t| (t, None))
        } else if backend == "whistle" {
            crate::transcribe::transcribe_audio_local_whistle(
                &chunk,
                &language,
                &user_dict_snapshot,
            )
            .map(|t| (t, None))
        } else if backend == "nemotron" {
            crate::transcribe::transcribe_audio_local_nemotron(
                &chunk,
                &language,
                &user_dict_snapshot,
            )
            .map(|t| (t, None))
        } else {
            crate::transcribe::transcribe_audio_local(&chunk, &language, &model, &composed_prompt)
                .map(|t| (t, None))
        };
        match result {
            Ok((text, ts_opt)) => {
                let delta = crate::chunked_stt::dedup_last_3_words(&transcript_acc, &text);
                if !delta.is_empty() {
                    if !transcript_acc.is_empty() && !transcript_acc.ends_with(' ') {
                        transcript_acc.push(' ');
                    }
                    transcript_acc.push_str(&delta);
                }
                if let Some(ts_json) = ts_opt {
                    if let Ok(serde_json::Value::Array(arr)) = serde_json::from_str(&ts_json) {
                        for mut entry in arr {
                            // Shift start/end into absolute file time.
                            if let Some(obj) = entry.as_object_mut() {
                                for key in ["start", "end"] {
                                    if let Some(v) = obj.get(key).and_then(|v| v.as_f64()) {
                                        obj.insert(
                                            key.to_string(),
                                            serde_json::json!(v + chunk_offset_secs),
                                        );
                                    }
                                }
                            }
                            word_ts_acc.push(entry);
                        }
                    }
                }
            }
            Err(e) => {
                // Continue — one bad chunk shouldn't kill the whole file.
                // Empty chunks are normal (long silence).
                log(&format!(
                    "[FileLoad] chunk {} at {:.0}s failed: {}",
                    idx, chunk_offset_secs, e
                ));
                crate::telemetry::report(
                    crate::telemetry::Subsystem::FileLoad,
                    "chunk_failed",
                    "local",
                    &e.to_string(),
                );
            }
        }
        emit_progress(end_secs, s, idx);
        true
    });
    if decoded == 0 {
        log("[FileLoad] file decoded to zero samples");
        return -2;
    }
    let total_secs = decoded as f64 / sample_rate as f64;
    log(&format!(
        "[FileLoad] decoded {} samples @ {} Hz ({:.1}s) in {} chunk(s)",
        decoded, sample_rate, total_secs, n_chunks
    ));

    if transcript_acc.trim().is_empty() {
        log("[FileLoad] all chunks produced empty transcripts");
        return -5;
    }
    let text = transcript_acc;

    // Auto-save to history with the word timestamps when the backend
    // produced them (parakeet); the others leave word_ts_acc empty.
    if let Ok(guard) = st.history_store.lock() {
        if let Some(ref store) = *guard {
            let saved_id = store
                .save(&text, history_language(&language), total_secs)
                .ok();
            if let (Some(id), false) = (saved_id, word_ts_acc.is_empty()) {
                let json = serde_json::Value::Array(word_ts_acc).to_string();
                let _ = store.update_word_timestamps(id, &json);
            }
        }
    }
    // Stats: same rationale as the cloud branch above — file load
    // contributes to the cumulative counters in Settings.
    let words = text.split_whitespace().count() as c_int;
    let _ = dimmy_update_stats(words, total_secs);

    write_to_buf(&text, out_buf, buf_len)
}

/// Group Deepgram per-word `(start_secs, word)` into speaker-turn lines:
/// `(start_ms, text)`. A new line starts when the gap to the previous word
/// exceeds `GAP_SECS` (a natural pause) or the current line gets long.
/// `offset_secs` shifts each word into absolute meeting time (the chunk's
/// start, since cloud chunking is at the provider's max-file size).
fn group_words_into_turns(words: &[(f64, String)], offset_secs: f64) -> Vec<(u128, String)> {
    const GAP_SECS: f64 = 1.3;
    const MAX_CHARS: usize = 240;
    let mut lines: Vec<(u128, String)> = Vec::new();
    let mut cur = String::new();
    let mut cur_start = 0.0_f64;
    let mut prev = f64::NEG_INFINITY;
    for (start, word) in words {
        let s = start + offset_secs;
        if cur.is_empty() {
            cur_start = s;
            cur.push_str(word);
        } else if s - prev > GAP_SECS || cur.len() + word.len() + 1 > MAX_CHARS {
            lines.push((
                (cur_start * 1000.0).max(0.0) as u128,
                std::mem::take(&mut cur),
            ));
            cur_start = s;
            cur.push_str(word);
        } else {
            cur.push(' ');
            cur.push_str(word);
        }
        prev = s;
    }
    if !cur.is_empty() {
        lines.push(((cur_start * 1000.0).max(0.0) as u128, cur));
    }
    lines
}

/// Parakeet's word-timestamp JSON (`[{"word","start","end"}]`, seconds from
/// the window start) as absolute diarization words.
use crate::diarize::parakeet_words;

/// Deepgram gives each word's start only; a word ends where the next begins,
/// capped at one second so a pause is not credited to the last speaker.
fn deepgram_words(words: &[(f64, String)], offset_secs: f64) -> Vec<crate::diarize::Word> {
    words
        .iter()
        .enumerate()
        .map(|(i, (s, t))| {
            let next = words.get(i + 1).map(|w| w.0).unwrap_or(s + 1.0);
            crate::diarize::Word {
                start: offset_secs + s,
                end: offset_secs + next.min(s + 1.0).max(*s),
                text: t.clone(),
            }
        })
        .collect()
}

use crate::diarize::lines_by_dominant_speaker;

/// Re-transcribe a meeting's PER-TRACK audio (`audio_mic` + `audio_system`),
/// rebuilding `transcripts.txt` in the SAME `[hh:mm:ss] [band] text` format the
/// live worker writes. The old "Regenerate transcript" path transcribed each
/// track as one blob, which collapsed the meeting into a single `[mic]` +
/// `[system]` block with no speaker turns and no timestamps. This restores both.
///
/// Backend-aware chunking (NEVER one HTTP POST per 15 s — that hammered cloud
/// providers with hundreds of calls):
/// - LOCAL (whisper / parakeet): fixed `meeting_chunk_secs` windows (default
///   15 s); timestamp = window start.
/// - CLOUD: chunk at the PROVIDER's max file size (a few big calls). Deepgram →
///   per-word timestamps grouped into turns; other providers → one line per
///   big chunk (coarse timestamps, but fast and never hangs).
///
/// Falls back to the combined `audio` mix (labeled `[mic]`) when no per-track
/// files exist. Uses `process_buffer_for_file_load` (highpass only — AGC NaNs
/// long files, CLAUDE.md AUDIO-001). rc: bytes written, -1 bad args, -2 no
/// audio, -3 write failed, -5 empty result, -6 cloud config incomplete,
/// -7 a meeting is recording (the pass steps aside; nothing is written),
/// -8 not enough free memory for the Nemotron pass (nothing is written).
///
/// # Safety
/// `dir_ptr` must be a valid NUL-terminated C string. `out_buf` must be a
/// valid writable buffer of `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_meeting_retranscribe(
    dir_ptr: *const c_char,
    out_buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if dir_ptr.is_null() || out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    let dir = match CStr::from_ptr(dir_ptr).to_str() {
        Ok(s) => s,
        Err(_) => return -1,
    };
    let dir_path = std::path::Path::new(dir);

    let mut bands: Vec<(&str, String)> = Vec::new();
    if let Some(p) = resolve_meeting_track(dir_path, "audio_mic") {
        bands.push(("mic", p));
    }
    if let Some(p) = resolve_meeting_track(dir_path, "audio_system") {
        bands.push(("system", p));
    }
    if bands.is_empty() {
        if let Some(p) = resolve_meeting_track(dir_path, "audio") {
            bands.push(("mic", p));
        }
    }
    if bands.is_empty() {
        log("[Retranscribe] no audio tracks in dir");
        return -2;
    }
    // The heaviest thing Dimmy does, and it runs right after a stop, when
    // the next call may already be starting. A recording in progress has the
    // machine: the pass gives way, the caller keeps the live transcript, and
    // "Regenerate transcript" can redo it once the meeting is over.
    let meeting_took_over = || {
        let active = meeting_is_active();
        if active {
            log("[Retranscribe] a meeting is recording — stepping aside (nothing written); regenerate after it ends");
        }
        active
    };
    if meeting_took_over() {
        return -7;
    }

    let st = state();
    let stt_mode = st
        .stt_mode
        .lock()
        .map(|m| m.clone())
        .unwrap_or_else(|_| "local".to_string());
    let is_local = stt_mode == "local";
    let backend = st
        .local_stt_backend
        .lock()
        .map(|b| b.clone())
        .unwrap_or_else(|_| "whisper".to_string());
    let backend = effective_local_backend(&backend).to_string();
    if is_local && backend == "nemotron" && !crate::nemotron::pass_fits() {
        log("[Retranscribe] not enough free memory for the Nemotron pass; the live transcript stays");
        return -8;
    }
    // Empty language = auto-detect; do not force "en" (see dimmy_transcribe_file).
    // Meeting bands are long enough that per-chunk whisper auto-detect is reliable.
    let language = st.language.lock().map(|l| l.clone()).unwrap_or_default();
    let model = st
        .local_model
        .lock()
        .map(|m| m.clone())
        .unwrap_or_else(|_| "ggml-base-q8_0.bin".to_string());
    let prompt_base = st.prompt.lock().map(|p| p.clone()).unwrap_or_default();
    let user_dict = st.user_dict.lock().map(|d| d.clone()).unwrap_or_default();
    let composed_prompt = crate::compose_stt_prompt(&prompt_base, &user_dict);

    // Cloud config (only when stt_mode != local).
    let api_url = st.api_url.lock().map(|u| u.clone()).unwrap_or_default();
    let api_model = st.api_model.lock().map(|m| m.clone()).unwrap_or_default();
    let api_key = st
        .api_key
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or_default();
    let cloud_rt = if !is_local {
        if api_url.is_empty() || api_key.is_empty() || api_model.is_empty() {
            log("[Retranscribe] cloud config incomplete (url/key/model)");
            return -6;
        }
        match tokio::runtime::Runtime::new() {
            Ok(r) => Some(r),
            Err(e) => {
                log(&format!("[Retranscribe] tokio runtime: {}", e));
                return -3;
            }
        }
    } else {
        None
    };

    // Chunk window — same default as the live worker so the re-transcribe
    // looks like the original (speaker turns at the same granularity).
    let chunk_secs = st
        .meeting_chunk_secs
        .lock()
        .map(|g| *g)
        .unwrap_or(15.0)
        .max(5.0);

    // Speaker labels: on when the user enabled them AND the model is on disk.
    // Words with timestamps are collected per track so each one can be put on
    // the speaker who said it; see `crate::diarize`.
    let diarize_on = st.diarization_enabled.lock().map(|b| *b).unwrap_or(false)
        && crate::diarize::model_present();
    if !diarize_on && st.diarization_enabled.lock().map(|b| *b).unwrap_or(false) {
        log("[Retranscribe] diarization enabled but the model is not downloaded");
    }
    let mut diar_bands: Vec<crate::diarize::BandTurns> = Vec::new();

    let mut lines: Vec<(u128, String, String)> = Vec::new();
    let tracks = bands.len();
    let transcribe_share = if diarize_on {
        crate::meeting::TRANSCRIBE_SHARE_WITH_SPEAKERS
    } else {
        1.0
    };
    // One figure for the whole job plus what it is doing, so a host can say
    // more than "Wrapping up" for the minutes this takes after a meeting.
    let progress = |track: usize, within: f64, stage: &str| {
        emit_event(
            "file_transcribe_progress",
            &serde_json::json!({
                "percent": crate::meeting::retranscribe_percent(track, tracks, within),
                "stage": stage,
            })
            .to_string(),
        );
    };
    for (track, (band, path)) in bands.iter().enumerate() {
        let band: &'static str = if *band == "system" { "system" } else { "mic" };
        let mut band_lines: Vec<(u128, String)> = Vec::new();
        let mut band_words: Vec<crate::diarize::Word> = Vec::new();
        // Streamed (file_stream.rs): a band of any length costs one window at
        // its native rate. Diarization needs the whole band at once, so only
        // when it runs is the band kept, at 16 kHz (~0.9 GB for 4 hours).
        let mut stream = match crate::file_stream::FileAudioStream::open(path) {
            Ok(s) => s,
            Err(e) => {
                log(&format!("[Retranscribe] decode {} failed: {}", band, e));
                crate::telemetry::report(
                    crate::telemetry::Subsystem::Meeting,
                    "retranscribe_decode_failed",
                    "",
                    &e.to_string(),
                );
                continue;
            }
        };
        let rate = stream.sample_rate;
        let mut took_over = false;
        let mut ds16k =
            diarize_on.then(|| crate::preprocess::StreamingDownsampler::new(rate, 16_000));
        let mut pcm16k_acc: Vec<f32> = Vec::new();
        let decoded = if is_local {
            // LOCAL: fixed `meeting_chunk_secs` windows (whisper context /
            // parakeet). Timestamp = window start.
            let chunk_samples = ((chunk_secs * rate as f32) as usize).max(rate as usize);
            crate::file_stream::for_each_window(&mut stream, chunk_samples, |c, s| {
                if meeting_took_over() {
                    took_over = true;
                    return false;
                }
                if let Some(ds) = ds16k.as_mut() {
                    ds.push(&c.audio.samples, &mut pcm16k_acc);
                }
                let start = c.start_sample;
                let window = c.audio;
                let elapsed_ms = (start as f64 / rate as f64 * 1000.0) as u128;
                let offset_secs = start as f64 / rate as f64;
                let text = if backend == "qwen" {
                    crate::transcribe::transcribe_audio_local_qwen(
                        &window,
                        &qwen_asr_variant(),
                        &language,
                    )
                    .unwrap_or_default()
                } else if backend == "nemotron" {
                    match crate::transcribe::transcribe_audio_local_nemotron_words(
                        &window,
                        &language,
                        &dictionary_keywords(),
                    ) {
                        Ok((t, words)) => {
                            if diarize_on {
                                band_words.extend(words.into_iter().map(|w| {
                                    crate::diarize::Word {
                                        start: w.start + offset_secs,
                                        end: w.end + offset_secs,
                                        text: w.text,
                                    }
                                }));
                            }
                            t
                        }
                        Err(_) => String::new(),
                    }
                } else if backend == "whistle" {
                    match crate::transcribe::transcribe_audio_local_whistle_words(
                        &window,
                        &language,
                        &dictionary_keywords(),
                    ) {
                        Ok((t, words)) => {
                            if diarize_on {
                                band_words.extend(words.into_iter().map(|w| {
                                    crate::diarize::Word {
                                        start: w.start + offset_secs,
                                        end: w.end + offset_secs,
                                        text: w.text,
                                    }
                                }));
                            }
                            t
                        }
                        Err(_) => String::new(),
                    }
                } else if backend == "parakeet" {
                    match crate::transcribe::transcribe_audio_local_parakeet_with_word_ts(&window) {
                        Ok((t, ts_json)) => {
                            if diarize_on {
                                band_words.extend(parakeet_words(&ts_json, offset_secs));
                            }
                            t
                        }
                        Err(_) => String::new(),
                    }
                } else if diarize_on {
                    match crate::transcribe::transcribe_audio_local_words(
                        &window,
                        &language,
                        &model,
                        &composed_prompt,
                    ) {
                        Ok((t, words)) => {
                            band_words.extend(words.into_iter().map(|w| crate::diarize::Word {
                                start: w.start + offset_secs,
                                end: w.end + offset_secs,
                                text: w.text,
                            }));
                            t
                        }
                        Err(_) => String::new(),
                    }
                } else {
                    crate::transcribe::transcribe_audio_local(
                        &window,
                        &language,
                        &model,
                        &composed_prompt,
                    )
                    .unwrap_or_default()
                };
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    band_lines.push((elapsed_ms, trimmed.to_string()));
                }
                progress(track, s.progress() * transcribe_share, band);
                true
            })
        } else {
            // CLOUD: chunk at the PROVIDER's max file size (a few big calls,
            // never one-per-15s). Deepgram → per-word timestamps grouped into
            // turns; other providers → one line per big chunk.
            let provider = crate::provider::Provider::from_url(&api_url);
            let is_deepgram = matches!(provider, crate::provider::Provider::Deepgram);
            // 16 kHz mono WAV = 2 bytes/sample; leave header headroom. Floor at
            // 30 s so a tiny max_file_bytes can't explode the call count.
            let max_16k = (provider.max_file_bytes().saturating_sub(4096) / 2).max(16_000 * 30);
            let win = (((max_16k as f64 / 16_000.0) * rate as f64) as usize).max(rate as usize);
            crate::file_stream::for_each_window(&mut stream, win, |c, s| {
                if meeting_took_over() {
                    took_over = true;
                    return false;
                }
                if let Some(ds) = ds16k.as_mut() {
                    ds.push(&c.audio.samples, &mut pcm16k_acc);
                }
                let pcm16k = crate::preprocess::downsample_to_16k(&c.audio.samples, rate);
                let wav = crate::audio::encode_wav(&pcm16k, 16000).unwrap_or_default();
                let chunk_start_secs = c.start_sample as f64 / rate as f64;
                if is_deepgram {
                    let words = cloud_rt
                        .as_ref()
                        .and_then(|rt| {
                            rt.block_on(crate::transcribe::transcribe_audio_deepgram_words(
                                &api_url,
                                &api_model,
                                &api_key,
                                &wav,
                                &language,
                                &composed_prompt,
                            ))
                            .ok()
                        })
                        .unwrap_or_default();
                    if diarize_on {
                        band_words.extend(deepgram_words(&words, chunk_start_secs));
                    }
                    for (ms, text) in group_words_into_turns(&words, chunk_start_secs) {
                        band_lines.push((ms, text));
                    }
                } else {
                    let text = cloud_rt
                        .as_ref()
                        .and_then(|rt| {
                            rt.block_on(crate::transcribe::transcribe_audio(
                                &api_url,
                                &api_model,
                                &api_key,
                                &wav,
                                &language,
                                &composed_prompt,
                            ))
                            .ok()
                        })
                        .unwrap_or_default();
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        band_lines.push(((chunk_start_secs * 1000.0) as u128, trimmed.to_string()));
                    }
                }
                progress(track, s.progress() * transcribe_share, band);
                true
            })
        };
        if took_over || meeting_took_over() {
            return -7;
        }
        if decoded == 0 {
            continue;
        }
        if let Some(ds) = ds16k.as_mut() {
            ds.finish(&mut pcm16k_acc);
        }
        let band_secs = decoded as f64 / rate as f64;
        let diarized = if diarize_on && !band_lines.is_empty() {
            progress(track, transcribe_share, "speakers");
            let pcm16k = std::mem::take(&mut pcm16k_acc);
            let t0 = std::time::Instant::now();
            match crate::diarize::diarize(&pcm16k) {
                Ok(d) => {
                    log(&format!(
                        "[Retranscribe] diarized {} ({:.0} s audio) in {:.1} s: {} speaker(s)",
                        band,
                        pcm16k.len() as f64 / 16_000.0,
                        t0.elapsed().as_secs_f64(),
                        d.speakers(1.0).len()
                    ));
                    let turns = if band_words.is_empty() {
                        lines_by_dominant_speaker(&band_lines, &d, band_secs)
                    } else {
                        crate::diarize::group_words(&band_words, &d)
                    };
                    diar_bands.push(crate::diarize::BandTurns {
                        band,
                        diar: d,
                        turns,
                    });
                    true
                }
                Err(e) => {
                    log(&format!("[Retranscribe] diarize {} failed: {}", band, e));
                    crate::telemetry::report(
                        crate::telemetry::Subsystem::Meeting,
                        "diarize_failed",
                        "",
                        &e.to_string(),
                    );
                    false
                }
            }
        } else {
            false
        };
        progress(track, 1.0, band);
        if !diarized {
            lines.extend(
                band_lines
                    .into_iter()
                    .map(|(ms, t)| (ms, band.to_string(), t)),
            );
        }
    }

    let prior = crate::diarize::load_speakers(dir_path);
    let (diar_lines, speakers) = crate::diarize::label_bands(diar_bands, &prior);
    lines.extend(diar_lines);
    if let Err(e) = crate::diarize::save_speakers(dir_path, &speakers) {
        log(&format!("[Retranscribe] write speakers.json failed: {}", e));
        crate::telemetry::report(
            crate::telemetry::Subsystem::Meeting,
            "speakers_write_failed",
            "",
            &e.to_string(),
        );
    }

    // Interleave the two bands by time (stable so mic precedes system on ties).
    lines.sort_by_key(|(ms, _, _)| *ms);
    let mut out = String::new();
    for (ms, band, text) in &lines {
        out.push_str(&format!(
            "[{}] [{}] {}\n",
            crate::meeting::format_elapsed(*ms),
            band,
            text
        ));
    }
    if out.trim().is_empty() {
        log("[Retranscribe] produced empty transcript");
        return -5;
    }
    if let Err(e) = crate::write_atomic(&dir_path.join("transcripts.txt"), out.as_bytes()) {
        log(&format!(
            "[Retranscribe] write transcripts.txt failed: {}",
            e
        ));
        crate::telemetry::report(
            crate::telemetry::Subsystem::Meeting,
            "transcript_write_failed",
            "",
            &e.to_string(),
        );
        return -3;
    }
    let engine = if is_local { backend.as_str() } else { "cloud" };
    crate::meeting::record_retranscribed(dir_path, lines.len(), engine);
    log(&format!(
        "[Retranscribe] {} dir='{}' -> {} lines, {} bytes",
        engine,
        dir,
        lines.len(),
        out.len()
    ));
    write_to_buf(&out, out_buf, buf_len)
}

/// Track that a meeting recording was started/stopped from one of the new
/// surfaces. `source` is mapped to a fixed categorical enum tag
/// (hotkey|menu|jumplist|other) before emitting — never forwarded verbatim, so
/// no host string can leak into telemetry.
///
/// # Safety
/// `source_ptr` must be null or a valid null-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_track_meeting_action(source_ptr: *const c_char) {
    let raw = if source_ptr.is_null() {
        ""
    } else {
        CStr::from_ptr(source_ptr).to_str().unwrap_or("")
    };
    let source: &'static str = match raw {
        "hotkey" => "hotkey",
        "menu" => "menu",
        "jumplist" => "jumplist",
        _ => "other",
    };
    crate::telemetry::track(crate::telemetry::Event::FeatureMeetingShortcut { source });
}

/// Open the shortcut recorder behind a settings dialog. From now until
/// `dimmy_hotkey_recorder_stop`, the keys the user presses build a new
/// shortcut instead of triggering the current ones, and every change is
/// published as one `hotkey_recorder` event:
///
/// `{"target":"command","keys":["Ctrl","Shift","D"],"combo":"ctrl+shift+d",
///   "can_save":true,"error":"","warnings":[],
///   "mods":{"win":false,"ctrl":true,"alt":false,"shift":true,"fn":false},
///   "native_key":68}`
///
/// `target` is `dictation` | `command` | `meeting` | `dictionary`.
/// `current_json` holds the shortcuts configured now, keyed the same way, so
/// the verdict can name a conflict. Returns 0, -1 for a null or unknown
/// target, -2 when `current_json` is not a JSON object.
///
/// # Safety
/// Both arguments must be null or valid null-terminated UTF-8 C strings.
#[no_mangle]
pub unsafe extern "C" fn dimmy_hotkey_recorder_start(
    target: *const c_char,
    current_json: *const c_char,
) -> c_int {
    if target.is_null() || current_json.is_null() {
        return -1;
    }
    let Some(t) = crate::hotkey_recorder::Target::parse(&CStr::from_ptr(target).to_string_lossy())
    else {
        return -1;
    };
    let Some(current) =
        crate::hotkey_recorder::Current::from_json(&CStr::from_ptr(current_json).to_string_lossy())
    else {
        return -2;
    };
    crate::hotkey_recorder::start(t, current);
    crate::log(&format!("[Hotkey] recorder opened for {}", t.id()));
    0
}

/// Close the shortcut recorder: the configured shortcuts work again.
/// Harmless when none is open.
#[no_mangle]
pub extern "C" fn dimmy_hotkey_recorder_stop() {
    if crate::hotkey_recorder::stop() {
        crate::log("[Hotkey] recorder closed");
    }
}

/// Feed the dictation session one input and get back what to do. One state
/// machine for every way a dictation starts, stops or is thrown away (see
/// `dictation_session.rs` for the table).
///
/// `input`: 1 press, 2 release, 3 stop (pill, menu, length cap),
/// 4 start failed, 5 delivered, 6 cancel. `kind` (press, release):
/// 0 dictation, 1 command. `mode` (press): 0 toggle, 1 hold.
/// Returns 0 nothing, 1 start, 2 finish (stop, transcribe, deliver, then
/// send 5), 3 discard (cancel the recording), 4 busy (the last dictation
/// is still being transcribed: tell the user); -1 for an unknown code.
#[no_mangle]
pub extern "C" fn dimmy_dictation_input(input: c_int, kind: c_int, mode: c_int) -> c_int {
    use crate::dictation_session::{Action, Input, Kind, Mode};
    let kind = match kind {
        0 => Kind::Dictation,
        1 => Kind::Command,
        2 => Kind::Execute,
        _ => return -1,
    };
    let mode = match mode {
        0 => Mode::Toggle,
        1 => Mode::Hold,
        _ => return -1,
    };
    let i = match input {
        1 => Input::Press(kind, mode),
        2 => Input::Release(kind),
        3 => Input::Stop,
        4 => Input::StartFailed,
        5 => Input::Delivered,
        6 => Input::Cancel,
        _ => return -1,
    };
    match crate::dictation_session::input(i) {
        Action::None => 0,
        Action::Start(_) => 1,
        Action::Finish => 2,
        Action::Discard => 3,
        Action::Busy => 4,
    }
}

/// The session's phase right now: 0 idle, 1 recording, 2 finishing
/// (transcribing and delivering). A read for the decisions hosts already
/// take at a moment in time ("is a dictation in progress?"), not a poll.
#[no_mangle]
pub extern "C" fn dimmy_dictation_phase() -> c_int {
    use crate::dictation_session::Phase;
    match crate::dictation_session::phase() {
        Phase::Idle => 0,
        Phase::Recording { .. } => 1,
        Phase::Finishing => 2,
    }
}

/// 1 while a shortcut dialog is recording, else 0. The macOS event taps
/// (HotkeyManager, DictHotkeyManager) check it on every key and step aside,
/// so pressing the current shortcut in the dialog doesn't fire it.
#[no_mangle]
pub extern "C" fn dimmy_hotkey_recorder_is_active() -> c_int {
    crate::hotkey_recorder::is_active() as c_int
}

/// macOS host: hand one key event from the sheet's event monitors to the
/// recorder (`native_code` = the keycode). Windows doesn't call this, its
/// keyboard hook feeds the recorder directly. Returns 1 when the key belongs
/// to the shortcut (consume it), 0 when it must reach the sheet (Tab, Enter,
/// Esc on their own) or no recorder is open.
#[no_mangle]
pub extern "C" fn dimmy_hotkey_recorder_key(native_code: u32, is_down: c_int) -> c_int {
    match crate::hotkey_recorder::feed(native_code, is_down != 0, false) {
        crate::hotkey_recorder::Decision::Pass => 0,
        _ => 1,
    }
}

// ── Telemetry ─────────────────────────────────────────────────────────
//
// Five FFI entries for the native UIs to drive the analytics opt-out
// toggle and read the anonymous ID for display in Settings → Privacy.
// Event submission itself is internal to core/ — UIs never construct
// or name events directly. See docs/dev/telemetry-plan.md §4.3.

/// Set the runtime telemetry-enabled flag. Returns 0 on success.
/// `enabled` is treated as a C-style bool: 0 = off, anything else = on.
#[no_mangle]
pub extern "C" fn dimmy_telemetry_set_enabled(enabled: c_int) -> c_int {
    crate::telemetry::set_enabled(enabled != 0);
    save_consent(&state().analytics_consent, enabled != 0);
    0
}

/// Record a consent answer and write it to disk at once: an answer that only
/// lived in memory came back as "yes" at the next launch.
fn save_consent(slot: &Mutex<Option<bool>>, answer: bool) {
    if let Ok(mut c) = slot.lock() {
        *c = Some(answer);
    }
    if let Ok(cfg) = crate::snapshot_config(state()) {
        save_config_file(&cfg);
    }
}

/// Read the current runtime telemetry-enabled flag. 0 = off, 1 = on.
#[no_mangle]
pub extern "C" fn dimmy_telemetry_is_enabled() -> c_int {
    if crate::telemetry::is_enabled() {
        1
    } else {
        0
    }
}

/// Write the anonymous ID into the caller-provided buffer.
/// Returns the number of bytes written, or -1 on error.
/// The ID is a 36-char UUIDv4 + null terminator (37 bytes total).
#[no_mangle]
pub extern "C" fn dimmy_telemetry_anonymous_id(out_buf: *mut c_char, buf_len: c_int) -> c_int {
    if out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    let id = crate::telemetry::anonymous_id();
    write_to_buf(id, out_buf, buf_len)
}

/// Forget the persisted anonymous ID. The next process launch will
/// generate a fresh one. Returns 0.
#[no_mangle]
pub extern "C" fn dimmy_telemetry_reset_anonymous_id() -> c_int {
    crate::telemetry::reset_anonymous_id();
    0
}

/// Read the build-time status of the telemetry pipeline as JSON.
/// Used by Settings → Privacy to surface "telemetry not configured
/// in this build" when the API key wasn't injected (e.g. local dev
/// builds without secrets).
///
/// Schema: `{"has_compiled_key": bool, "enabled": bool,
///          "has_compiled_dsn": bool, "crash_enabled": bool}`
///
/// Returns the byte length written, or -1 on error.
#[no_mangle]
pub extern "C" fn dimmy_telemetry_status(out_buf: *mut c_char, buf_len: c_int) -> c_int {
    if out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    let json = serde_json::json!({
        "has_compiled_key": crate::telemetry::has_compiled_key(),
        "enabled": crate::telemetry::is_enabled(),
        "has_compiled_dsn": crate::telemetry::has_compiled_dsn(),
        "crash_enabled": crate::telemetry::is_crash_enabled(),
    });
    let s = serde_json::to_string(&json).unwrap_or_else(|_| "{}".to_string());
    write_to_buf(&s, out_buf, buf_len)
}

/// Set the runtime crash-reporting enabled flag (Sentry pipeline).
/// Independent of the analytics toggle. Returns 0.
#[no_mangle]
pub extern "C" fn dimmy_telemetry_set_crash_enabled(enabled: c_int) -> c_int {
    crate::telemetry::set_crash_enabled(enabled != 0);
    save_consent(&state().crash_reports_consent, enabled != 0);
    0
}

/// A native crash from the previous launch is waiting for the user's answer
/// (crash reports are off or not answered yet). Returns 1 exactly once per
/// crash: the host shows its "Dimmy closed unexpectedly" dialog now, then
/// calls `dimmy_crash_report_resolve`. 0 = nothing to ask.
#[no_mangle]
pub extern "C" fn dimmy_crash_report_prompt() -> c_int {
    if crate::telemetry::crash_prompt::take_prompt() {
        1
    } else {
        0
    }
}

/// The user's answer to that dialog. `send` 1 = send this one report even
/// though crash reports are off; 0 = delete it. Returns 1 sent, 0 deleted,
/// -1 nothing was pending. "Always send" is the host's existing
/// `dimmy_telemetry_set_crash_enabled(1)`, called before this.
#[no_mangle]
pub extern "C" fn dimmy_crash_report_resolve(send: c_int) -> c_int {
    crate::telemetry::crash_prompt::resolve(send != 0)
}

/// The dialog's words, localized. `kind`: `title` | `body` | `send` |
/// `dont_send` | `always`. Returns bytes written, or -1 for an unknown kind.
///
/// # Safety
/// `kind_ptr` and `lang_ptr` must be null or valid NUL-terminated strings;
/// `out_buf` must be writable for `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_crash_report_text(
    kind_ptr: *const c_char,
    lang_ptr: *const c_char,
    out_buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if kind_ptr.is_null() || lang_ptr.is_null() {
        return -1;
    }
    let Ok(kind) = CStr::from_ptr(kind_ptr).to_str() else {
        return -1;
    };
    let lang = CStr::from_ptr(lang_ptr).to_str().unwrap_or("en");
    match crate::telemetry::crash_prompt::text(kind, lang) {
        Some(text) => write_to_buf(text, out_buf, buf_len),
        None => -1,
    }
}

/// Read the runtime crash-reporting enabled flag. 0 = off, 1 = on.
#[no_mangle]
pub extern "C" fn dimmy_telemetry_is_crash_enabled() -> c_int {
    if crate::telemetry::is_crash_enabled() {
        1
    } else {
        0
    }
}

/// Submit user-provided feedback to Sentry.
///
/// `kind_ptr`: `bug`, `feature`, or `general`. Defaults to `general`
///   if null or unknown.
/// `message_ptr`: required, the user's text. Up to 4 KB after
///   sanitisation. Null or empty → no-op (returns 0).
/// `email_ptr`: optional. May be null. Empty/whitespace → not included.
///
/// Returns a status the host UI surfaces truthfully (no blanket
/// "Sent!"):
///   `1`  enqueued for delivery (best-effort, no delivery confirmation)
///   `0`  empty message — no-op
///   `-1` precondition failure (invalid UTF-8)
///   `-2` telemetry disabled by the user → host shows "enable & send"
///   `-3` no Sentry DSN compiled in (dev / source build) — not available
///
/// # Safety
/// All non-null string pointers must be valid null-terminated UTF-8.
#[no_mangle]
pub unsafe extern "C" fn dimmy_telemetry_capture_feedback(
    kind_ptr: *const c_char,
    message_ptr: *const c_char,
    email_ptr: *const c_char,
) -> c_int {
    if message_ptr.is_null() {
        return 0; // empty feedback is a no-op, not an error
    }
    let message = match CStr::from_ptr(message_ptr).to_str() {
        Ok(s) if !s.trim().is_empty() => s,
        Ok(_) => return 0,   // empty → no-op
        Err(_) => return -1, // invalid UTF-8 → precondition failure
    };
    let kind = if kind_ptr.is_null() {
        "general"
    } else {
        CStr::from_ptr(kind_ptr).to_str().unwrap_or("general")
    };
    let email_owned;
    let email = if email_ptr.is_null() {
        None
    } else {
        match CStr::from_ptr(email_ptr).to_str() {
            Ok(s) if !s.trim().is_empty() => {
                email_owned = s.to_string();
                Some(email_owned.as_str())
            }
            _ => None,
        }
    };
    crate::telemetry::capture_feedback(kind, message, email) as c_int
}

/// Send an exception the host UI caught to Sentry (crash-report consent
/// only). Unhandled exceptions, unobserved tasks, swallowed exceptions in
/// paths that matter, and UI-thread hangs.
///
/// `host_ptr`: `windows` | `macos` | `linux`.
/// `source_ptr`: where it was caught, a slug (`appdomain_unhandled`,
///   `unobserved_task`, `ui_hang`, `update_check`, …).
/// `type_ptr`: the exception type name (`System.NullReferenceException`).
/// `frames_ptr`: may be null. One frame per line, innermost first,
///   `function \t file \t line`. Only the file name is kept.
/// `fatal`: 1 when the process is about to die; the call then blocks up
///   to 2 s so the event is sent.
///
/// NEVER pass the exception message: it carries paths and user text.
///
/// Returns 1 sent · -1 invalid input · -2 no consent · -3 no DSN.
///
/// # Safety
/// All non-null pointers must be valid null-terminated UTF-8.
#[no_mangle]
pub unsafe extern "C" fn dimmy_telemetry_capture_host_exception(
    host_ptr: *const c_char,
    source_ptr: *const c_char,
    type_ptr: *const c_char,
    frames_ptr: *const c_char,
    fatal: c_int,
) -> c_int {
    if host_ptr.is_null() || source_ptr.is_null() || type_ptr.is_null() {
        return -1;
    }
    let (Ok(host), Ok(source), Ok(ty)) = (
        CStr::from_ptr(host_ptr).to_str(),
        CStr::from_ptr(source_ptr).to_str(),
        CStr::from_ptr(type_ptr).to_str(),
    ) else {
        return -1;
    };
    let frames = if frames_ptr.is_null() {
        ""
    } else {
        CStr::from_ptr(frames_ptr).to_str().unwrap_or("")
    };
    // Reached from crash handlers: a panic here would turn one crash into
    // an abort that loses the report.
    std::panic::catch_unwind(|| {
        crate::telemetry::capture_host_exception(host, source, ty, frames, fatal == 1)
    })
    .unwrap_or(-1) as c_int
}

// ── Typed telemetry dispatcher (host-driven events) ──────────────
//
// Many events fire from UI surfaces that Rust doesn't see directly:
// pill scroll gestures, the "Run recap" button on the File Load
// card, Notion send result, update channel toggle, etc. Rather than
// add one bespoke FFI per event (and grow the surface area by ~14
// fns), we expose a single typed dispatcher that takes the event
// name + a JSON property object.
//
// The Rust side parses the name + props, constructs the matching
// typed `Event` variant, and falls into the existing
// `telemetry::track` path (so all the same privacy/scrubbing rules
// apply). Unknown event names or malformed props return -2 so the
// host can log + ignore — never abort.
//
// Privacy contract: the host MUST pass categorical values only —
// e.g. `source: "hotkey"`, `provider: "anthropic"`,
// `audio_secs_bucket: "120_600"`. The dispatcher does NOT bucket
// numeric values for you because the bucket choice is per-event.
// PostHog dashboards depend on stable bucket labels.

/// Track an event by name with a JSON props object. Returns:
///   0  emitted
///  -1  invalid input (null name, non-UTF-8, malformed JSON)
///  -2  unknown event name (host fell out of date with the Rust
///      schema; safe to ignore)
///
/// # Safety
/// `name_ptr` must be a valid null-terminated UTF-8 string.
/// `props_json_ptr` may be null (= no properties) or must be a
/// valid null-terminated UTF-8 string containing a JSON object.
#[no_mangle]
pub unsafe extern "C" fn dimmy_telemetry_track_typed(
    name_ptr: *const c_char,
    props_json_ptr: *const c_char,
) -> c_int {
    if name_ptr.is_null() {
        return -1;
    }
    let name = match unsafe { CStr::from_ptr(name_ptr) }.to_str() {
        Ok(s) => s,
        Err(_) => return -1,
    };
    let props: serde_json::Value = if props_json_ptr.is_null() {
        serde_json::Value::Null
    } else {
        let s = match unsafe { CStr::from_ptr(props_json_ptr) }.to_str() {
            Ok(s) => s,
            Err(_) => return -1,
        };
        if s.trim().is_empty() {
            serde_json::Value::Null
        } else {
            match serde_json::from_str(s) {
                Ok(v) => v,
                Err(_) => return -1,
            }
        }
    };

    // Tiny helpers to fetch typed fields with safe defaults. We
    // never `unwrap()` — bad input from the host degrades to an
    // empty-string / false-bool, never a panic.
    let prop_str = |key: &str| -> String {
        props
            .get(key)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    let prop_static = |key: &str, allowed: &[&'static str]| -> &'static str {
        let v = props.get(key).and_then(|v| v.as_str()).unwrap_or("");
        for &a in allowed {
            if a == v {
                return a;
            }
        }
        "unknown"
    };
    let prop_bool =
        |key: &str| -> bool { props.get(key).and_then(|v| v.as_bool()).unwrap_or(false) };

    let event = match name {
        "user_dict.word_added" => Some(crate::telemetry::Event::UserDictWordAdded {
            source: prop_static("source", &["hotkey", "services_menu", "settings_ui"]),
        }),
        "user_dict.word_removed" => Some(crate::telemetry::Event::UserDictWordRemoved),
        "meeting.recap_completed" => Some(crate::telemetry::Event::MeetingRecapCompleted {
            provider: prop_static(
                "provider",
                &[
                    "groq",
                    "openai",
                    "anthropic",
                    "gemini",
                    "openrouter",
                    "local",
                    "unset",
                ],
            ),
            recap_model_bucket: prop_static(
                "recap_model_bucket",
                &[
                    "opus",
                    "sonnet",
                    "haiku",
                    "gemini_pro",
                    "gemini_flash",
                    "gpt_5",
                    "gpt_4",
                    "llama",
                    "gemma",
                    "default",
                    "other",
                ],
            ),
            processing_ms_bucket: prop_static(
                "processing_ms_bucket",
                &[
                    "lt_500",
                    "500_2000",
                    "2000_10000",
                    "10000_60000",
                    "ge_60000",
                ],
            ),
            success: prop_bool("success"),
            // Categorical bucket, never free text — the host passes the
            // category it got from the `error` event, or "" on success.
            error_category: prop_str("error_category"),
        }),
        "meeting.imported_from_file" => Some(crate::telemetry::Event::MeetingImportedFromFile),
        "file_load.started" => Some(crate::telemetry::Event::FileLoadStarted {
            source: prop_static("source", &["drop", "picker"]),
            audio_secs_bucket: prop_static(
                "audio_secs_bucket",
                &[
                    "lt_30",
                    "30_120",
                    "120_600",
                    "600_1800",
                    "1800_3600",
                    "ge_3600",
                ],
            ),
        }),
        "file_load.completed" => Some(crate::telemetry::Event::FileLoadCompleted {
            audio_secs_bucket: prop_static(
                "audio_secs_bucket",
                &[
                    "lt_30",
                    "30_120",
                    "120_600",
                    "600_1800",
                    "1800_3600",
                    "ge_3600",
                ],
            ),
            processing_ms_bucket: prop_static(
                "processing_ms_bucket",
                &[
                    "lt_500",
                    "500_2000",
                    "2000_10000",
                    "10000_60000",
                    "ge_60000",
                ],
            ),
            words_bucket: prop_static(
                "words_bucket",
                &["0", "1_50", "51_200", "201_1000", "1001_5000", "ge_5000"],
            ),
            success: prop_bool("success"),
        }),
        "notion.connected" => Some(crate::telemetry::Event::NotionConnected),
        "notion.disconnected" => Some(crate::telemetry::Event::NotionDisconnected),
        "notion.recap_sent" => Some(crate::telemetry::Event::NotionRecapSent {
            auto: prop_bool("auto"),
            ok: prop_bool("ok"),
        }),
        "app_rules.added" => Some(crate::telemetry::Event::AppRuleAdded),
        "app_rules.removed" => Some(crate::telemetry::Event::AppRuleRemoved),
        "app_rules.reordered" => Some(crate::telemetry::Event::AppRuleReordered),
        "pill.visibility_toggled" => Some(crate::telemetry::Event::PillVisibilityToggled {
            visible: prop_bool("visible"),
            source: prop_static(
                "source",
                &["settings", "tray", "jumplist", "hotkey", "dock_menu"],
            ),
        }),
        "pill.style_scrolled" => Some(crate::telemetry::Event::PillStyleScrolled),
        "pill.language_scrolled" => Some(crate::telemetry::Event::PillLanguageScrolled),
        "pill.context_menu_opened" => Some(crate::telemetry::Event::PillContextMenuOpened),
        "update.channel_changed" => Some(crate::telemetry::Event::UpdateChannelChanged {
            from: prop_static("from", &["stable", "prerelease"]),
            to: prop_static("to", &["stable", "prerelease"]),
        }),
        "update.apply_deferred" => Some(crate::telemetry::Event::UpdateApplyDeferred),
        "permission.granted" => Some(crate::telemetry::Event::PermissionGranted {
            service: prop_static(
                "service",
                &["microphone", "accessibility", "input_monitoring"],
            ),
        }),
        "permission.denied" => Some(crate::telemetry::Event::PermissionDenied {
            service: prop_static(
                "service",
                &["microphone", "accessibility", "input_monitoring"],
            ),
        }),
        // claude_code.* — login funnel emitted from the host polling
        // loop. The `claude_code.invocation` event lives Rust-side
        // (emitted from `process_text` / `process_raw_prompt`) so the
        // host doesn't dispatch it.
        "claude_code.login_completed" => Some(crate::telemetry::Event::ClaudeCodeLoginCompleted {
            outcome: prop_static("outcome", &["success", "timeout", "spawn_failed"]),
        }),
        "codex.login_completed" => Some(crate::telemetry::Event::CodexLoginCompleted {
            outcome: prop_static("outcome", &["success", "timeout", "spawn_failed"]),
        }),
        "gemini_cli.login_completed" => Some(crate::telemetry::Event::GeminiCliLoginCompleted {
            outcome: prop_static("outcome", &["success", "timeout", "spawn_failed"]),
        }),
        "kimi_cli.login_completed" => Some(crate::telemetry::Event::KimiCliLoginCompleted {
            outcome: prop_static("outcome", &["success", "timeout", "spawn_failed"]),
        }),
        // onboarding.* — wizard funnel emitted from the host wizard
        // window (Win OnboardingWindow, Mac OnboardingContainerView).
        // Step names are categorical so dashboards can build funnels
        // without per-version drift: welcome → permissions (Mac
        // only) → provider → shortcut → model_download (Mac only) →
        // try_it. `path` on `.completed` records whether the user
        // landed on cloud STT or local STT — drives the onboarding
        // success-by-path dashboard.
        "onboarding.started" => Some(crate::telemetry::Event::OnboardingStarted),
        "onboarding.step_completed" => Some(crate::telemetry::Event::OnboardingStepCompleted {
            step: prop_static(
                "step",
                &[
                    "welcome",
                    "permissions",
                    "provider",
                    "shortcut",
                    "model_download",
                    "try_it",
                    "stay_updated",
                ],
            ),
        }),
        "onboarding.completed" => Some(crate::telemetry::Event::OnboardingCompleted {
            path: prop_static("path", &["cloud", "local", "unknown"]),
            duration_secs: props
                .get("duration_secs")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
        }),
        "onboarding.abandoned" => Some(crate::telemetry::Event::OnboardingAbandoned {
            last_step: prop_static(
                "last_step",
                &[
                    "welcome",
                    "permissions",
                    "provider",
                    "shortcut",
                    "model_download",
                    "try_it",
                    "stay_updated",
                ],
            ),
        }),
        _ => None,
    };
    // `prop_str` is unused for now — kept available for any future
    // event variants that legitimately accept a free-form string
    // field (e.g. a future categorical that the host passes raw).
    let _ = prop_str;

    match event {
        Some(e) => {
            crate::telemetry::track(e);
            0
        }
        None => -2,
    }
}

// ── Autostart ─────────────────────────────────────────────────────

/// Enable or disable launch-at-login. Returns 0 on success, -1 on
/// any OS-level failure (registry write denied, plist directory
/// missing, exe path unresolvable, …). On success, also emits a
/// `config.autostart_changed` PostHog event so dashboards see the
/// flip rate.
///
/// The C# UI is expected to bind this as a real toggle — on
/// non-zero return, the UI should NOT flip its `IsOn` state and
/// should surface an error, otherwise the user sees "the switch
/// went on but autostart did nothing" and quietly loses trust.
#[no_mangle]
pub extern "C" fn dimmy_autostart_set_enabled(enabled: c_int) -> c_int {
    let want = enabled != 0;
    match crate::autostart::set_enabled(want) {
        Ok(()) => {
            log(&format!("[autostart] set enabled={}", want));
            crate::telemetry::track(crate::telemetry::Event::ConfigAutostartChanged {
                enabled: want,
            });
            0
        }
        Err(e) => {
            log(&format!("[autostart] set failed: {}", e));
            crate::telemetry::report(
                crate::telemetry::Subsystem::Config,
                "autostart_failed",
                "",
                &e.to_string(),
            );
            -1
        }
    }
}

/// Read the current autostart state. Returns 1 if the autostart
/// entry is present, 0 if not (or if we couldn't tell — see
/// `crate::autostart::is_enabled` for the swallowed-error rationale).
#[no_mangle]
pub extern "C" fn dimmy_autostart_is_enabled() -> c_int {
    if crate::autostart::is_enabled() {
        1
    } else {
        0
    }
}

/// Get history stats as JSON. Returns bytes written or -1.
#[no_mangle]
pub extern "C" fn dimmy_history_stats(buf: *mut c_char, buf_len: c_int) -> c_int {
    let st = state();
    if let Ok(guard) = st.history_store.lock() {
        if let Some(ref store) = *guard {
            match store.stats() {
                Ok(stats) => {
                    let json = serde_json::json!({
                        "total_words": stats.total_words,
                        "total_sessions": stats.total_sessions,
                        "total_duration": stats.total_duration,
                    });
                    write_to_buf(&json.to_string(), buf, buf_len)
                }
                Err(_) => -1,
            }
        } else {
            -1
        }
    } else {
        -1
    }
}

// ── Licensing ───────────────────────────────────────────────────────
//
// Native UI surface over license::*. The module is always compiled; with
// `license-client` off, status calls return `Unrestricted` and HTTP calls
// still work (server returns tokens we just can't verify) — UI should
// branch on the embedded pubkey emptiness if it cares about the difference.

use crate::license::{self, LicenseStatus, Tier};
use crate::telemetry::{events::Event, track};

/// Bucket a reqwest::Error into a small set of categorical strings so we
/// can emit telemetry without leaking the URL or full error chain. The
/// raw `reqwest::Error` Display impl can include the request URL which
/// in turn contains the activation code — that's PII. This helper keeps
/// the cardinality bounded.
fn license_error_category(e: &reqwest::Error) -> &'static str {
    if e.is_timeout() {
        "timeout"
    } else if e.is_connect() {
        "network"
    } else if let Some(s) = e.status() {
        if s.is_client_error() {
            "server_4xx"
        } else if s.is_server_error() {
            "server_5xx"
        } else {
            "server_other"
        }
    } else {
        "unknown"
    }
}

fn tier_str_from_token() -> &'static str {
    // After save, the disk file holds the new token. Decode the tier
    // off the persisted state so the event tier matches what was written
    // (rather than what the caller passed in, which they didn't here).
    match license::check_status() {
        LicenseStatus::Active { tier, .. } => tier_str(tier),
        LicenseStatus::TrialActive { .. } => "trial",
        _ => "unknown",
    }
}

/// Server URL for /api/* calls. Mutable at runtime so the UI can point
/// at a dev server without recompiling. Defaults to the PoC localhost.
static LICENSING_SERVER_URL: OnceLock<Mutex<String>> = OnceLock::new();

fn licensing_server_url() -> String {
    LICENSING_SERVER_URL
        .get_or_init(|| Mutex::new(license::DEFAULT_SERVER_URL.to_string()))
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|_| license::DEFAULT_SERVER_URL.to_string())
}

fn write_license_err(buf: *mut c_char, buf_len: c_int, msg: &str) -> c_int {
    let json = serde_json::json!({"ok": false, "error": msg}).to_string();
    write_to_buf(&json, buf, buf_len)
}

fn tier_str(t: Tier) -> &'static str {
    match t {
        Tier::Trial => "trial",
        Tier::Monthly => "monthly",
        Tier::Annual => "annual",
        Tier::Lifetime => "lifetime",
    }
}

#[derive(serde::Serialize)]
struct LicenseStatusWire {
    kind: &'static str,
    tier: Option<&'static str>,
    days_remaining: Option<i64>,
    days_offline: Option<u32>,
    error: Option<String>,
    cloud_enabled: bool,
    updates_enabled: bool,
    /// Active scope list — drives the per-feature ✅/❌ grid in UI.
    /// Empty for non-active states; full vocabulary for Unrestricted.
    scopes: Vec<String>,
    /// Unix epoch seconds when an Active subscription with cancel-at-
    /// period-end will lapse. UI renders "Cancels on YYYY-MM-DD" subtitle.
    /// `null` for everything except Active state with cancel scheduled.
    cancels_at: Option<i64>,
}

impl From<LicenseStatus> for LicenseStatusWire {
    fn from(s: LicenseStatus) -> Self {
        let cloud_enabled = s.cloud_enabled();
        let updates_enabled = s.updates_enabled();
        let scopes = s.scopes();
        let mut cancels_at: Option<i64> = None;
        let (kind, tier, days_remaining, days_offline, error) = match s {
            LicenseStatus::Unrestricted => ("Unrestricted", None, None, None, None),
            LicenseStatus::NotFound => ("NotFound", None, None, None, None),
            LicenseStatus::Invalid(e) => ("Invalid", None, None, None, Some(e)),
            LicenseStatus::TrialActive { days_remaining, .. } => (
                "TrialActive",
                Some("trial"),
                Some(days_remaining as i64),
                None,
                None,
            ),
            LicenseStatus::TrialExpired => ("TrialExpired", Some("trial"), None, None, None),
            LicenseStatus::Active {
                tier,
                days_remaining,
                cancels_at: ca,
                ..
            } => {
                cancels_at = ca;
                (
                    "Active",
                    Some(tier_str(tier)),
                    Some(days_remaining),
                    None,
                    None,
                )
            }
            LicenseStatus::Expired => ("Expired", None, None, None, None),
            LicenseStatus::Suspended { tier, days_offline } => (
                "Suspended",
                Some(tier_str(tier)),
                None,
                Some(days_offline),
                None,
            ),
        };
        Self {
            kind,
            tier,
            days_remaining,
            days_offline,
            error,
            cloud_enabled,
            updates_enabled,
            scopes,
            cancels_at,
        }
    }
}

/// Override the licensing server URL at runtime. **Debug or `test-ffi`
/// only** — release binaries simply do not export the symbol (the
/// `test-ffi` release build that CI's FFI suites use never ships; the
/// installer gate refuses a DLL built with it). Used only by scripted local tests that point a
/// debug build at an alternative endpoint (e.g. a `wrangler dev` mock
/// running on a different port). Release builds embed the URL via
/// `DIMMY_LICENSE_SERVER_URL` at compile time and refuse to be
/// re-pointed at runtime — the previous "Settings → Advanced → server
/// URL" UI is gone for the same reason: any production user able to
/// flip endpoint is one click from talking to a server we don't
/// control with a token they didn't earn.
/// Returns 0 on success, -1 on null/empty input, -2 on mutex poisoning.
///
/// # Safety
/// `url_ptr` must be a valid null-terminated UTF-8 C string.
#[cfg(any(debug_assertions, feature = "test-ffi"))]
#[no_mangle]
pub unsafe extern "C" fn dimmy_license_set_server_url(url_ptr: *const c_char) -> c_int {
    if url_ptr.is_null() {
        return -1;
    }
    let url = unsafe { CStr::from_ptr(url_ptr) }
        .to_string_lossy()
        .into_owned();
    if url.trim().is_empty() {
        return -1;
    }
    let cell =
        LICENSING_SERVER_URL.get_or_init(|| Mutex::new(license::DEFAULT_SERVER_URL.to_string()));
    match cell.lock() {
        Ok(mut g) => {
            *g = url;
            0
        }
        Err(_) => -2,
    }
}

/// Return the current license status as a JSON object. Schema:
///
/// ```json
/// {
///   "kind": "Unrestricted|NotFound|Invalid|TrialActive|TrialExpired|Active|Expired|Suspended",
///   "tier": "trial|monthly|annual|lifetime" | null,
///   "days_remaining": number | null,
///   "days_offline": number | null,
///   "error": string | null,
///   "cloud_enabled": bool,
///   "updates_enabled": bool
/// }
/// ```
///
/// Returns the number of bytes written to `buf` (excluding null), or -1 on bad args.
#[no_mangle]
pub extern "C" fn dimmy_license_status_json(buf: *mut c_char, buf_len: c_int) -> c_int {
    let status = license::check_status();
    let wire: LicenseStatusWire = status.into();
    let json = serde_json::to_string(&wire)
        .unwrap_or_else(|_| r#"{"kind":"Invalid","error":"serialize"}"#.to_string());
    write_to_buf(&json, buf, buf_len)
}

/// `POST /api/trial/start` via FFI. Writes JSON `{ok, magic_link?, error?}` to buf.
/// Sync-blocking on a fresh tokio runtime.
///
/// # Safety
/// `email_ptr` must be a valid null-terminated UTF-8 C string. `buf` must
/// point to at least `buf_len` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_license_request_trial(
    email_ptr: *const c_char,
    buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if email_ptr.is_null() {
        return write_license_err(buf, buf_len, "email required");
    }
    let email = unsafe { CStr::from_ptr(email_ptr) }
        .to_string_lossy()
        .into_owned();
    if email.trim().is_empty() {
        return write_license_err(buf, buf_len, "email required");
    }
    let server = licensing_server_url();
    let rt = match tokio::runtime::Runtime::new() {
        Ok(r) => r,
        Err(e) => return write_license_err(buf, buf_len, &format!("runtime: {}", e)),
    };
    let result = rt.block_on(license::request_trial(&server, &email));
    let json = match result {
        Ok(r) => serde_json::json!({"ok": true, "magic_link": r.magic_link}),
        Err(e) => serde_json::json!({"ok": false, "error": format!("{}", e)}),
    };
    write_to_buf(&json.to_string(), buf, buf_len)
}

/// `GET /api/activate?code=…&device_label=…` via FFI. On success, persists the
/// returned token to `~/.config/dimmy/license.json` and stamps last_online_check.
/// Writes JSON `{ok, error?}` to buf.
///
/// # Safety
/// `code_ptr` and `label_ptr` must be valid null-terminated UTF-8 C strings
/// (`label_ptr` may be null — falls back to a generic device label). `buf`
/// must point to at least `buf_len` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_license_redeem(
    code_ptr: *const c_char,
    label_ptr: *const c_char,
    buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if code_ptr.is_null() {
        return write_license_err(buf, buf_len, "code required");
    }
    let code = unsafe { CStr::from_ptr(code_ptr) }
        .to_string_lossy()
        .into_owned();
    if code.trim().is_empty() {
        return write_license_err(buf, buf_len, "code required");
    }
    let label = if label_ptr.is_null() {
        "Unknown device".to_string()
    } else {
        let s = unsafe { CStr::from_ptr(label_ptr) }
            .to_string_lossy()
            .into_owned();
        if s.trim().is_empty() {
            "Unknown device".to_string()
        } else {
            s
        }
    };
    let server = licensing_server_url();
    let rt = match tokio::runtime::Runtime::new() {
        Ok(r) => r,
        Err(e) => return write_license_err(buf, buf_len, &format!("runtime: {}", e)),
    };
    let result = rt.block_on(license::redeem_activation_code(&server, &code, &label));
    let json = match result {
        Ok(r) => match license::save_license_file(&r.token) {
            Ok(()) => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                let _ = license::set_last_online_check(now);
                track(Event::LicenseActivated {
                    tier: tier_str_from_token(),
                });
                serde_json::json!({"ok": true})
            }
            Err(e) => {
                track(Event::LicenseActivationFailed {
                    error_category: "disk",
                });
                serde_json::json!({"ok": false, "error": format!("save: {}", e)})
            }
        },
        Err(e) => {
            let cat = license_error_category(&e);
            track(Event::LicenseActivationFailed {
                error_category: cat,
            });
            serde_json::json!({"ok": false, "error": format!("{}", e)})
        }
    };
    write_to_buf(&json.to_string(), buf, buf_len)
}

/// `POST /api/refresh` via FFI. Reads the current token from disk, posts it,
/// writes back the rotated one. Writes JSON `{ok, error?}` to buf.
#[no_mangle]
pub extern "C" fn dimmy_license_refresh(buf: *mut c_char, buf_len: c_int) -> c_int {
    let json = refresh_license_at(&licensing_server_url());
    write_to_buf(&json.to_string(), buf, buf_len)
}

/// On a definitive rejection (see `RefreshError::is_revocation`) the stored
/// token is deleted, so the license falls back to `NotFound` (free) now
/// instead of after `max_offline` days. The result carries `revoked: true`.
fn refresh_license_at(server: &str) -> serde_json::Value {
    let err = |msg: String| serde_json::json!({"ok": false, "error": msg});
    let token = match license::load_license_file() {
        Ok(Some(t)) => t,
        Ok(None) => return err("no license file".into()),
        Err(e) => return err(format!("load: {}", e)),
    };
    let rt = match tokio::runtime::Runtime::new() {
        Ok(r) => r,
        Err(e) => return err(format!("runtime: {}", e)),
    };
    let result = rt.block_on(license::refresh_token(server, &token));
    match result {
        Ok(r) => match license::save_license_file(&r.token) {
            Ok(()) => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                let _ = license::set_last_online_check(now);
                track(Event::LicenseRefreshed {
                    tier: tier_str_from_token(),
                });
                serde_json::json!({"ok": true})
            }
            Err(e) => {
                track(Event::LicenseRefreshFailed {
                    error_category: "disk",
                });
                serde_json::json!({"ok": false, "error": format!("save: {}", e)})
            }
        },
        Err(e) => {
            let error_category = match &e {
                license::RefreshError::Http(h) => license_error_category(h),
                license::RefreshError::Rejected { status, .. } if *status >= 500 => "server_5xx",
                license::RefreshError::Rejected { .. } => "server_4xx",
            };
            track(Event::LicenseRefreshFailed { error_category });
            if !e.is_revocation() {
                return err(format!("{}", e));
            }
            if let Err(io) = license::forget_license() {
                return err(format!("revoked, but removing the token failed: {}", io));
            }
            serde_json::json!({"ok": false, "revoked": true, "error": format!("{}", e)})
        }
    }
}

/// `POST /api/checkout/create { tier, token? }` via FFI. Token is read
/// from disk if present (carries email_hash for trial→paid linkage,
/// otherwise anonymous purchase from the NotFound state). Writes JSON
/// `{ok, url?, error?}` to buf — caller opens `url` in the system browser.
///
/// # Safety
/// `tier_ptr` must be a valid null-terminated UTF-8 C string.
/// `buf` must point to at least `buf_len` bytes of writable memory.
#[no_mangle]
pub unsafe extern "C" fn dimmy_license_checkout_url(
    tier_ptr: *const c_char,
    email_ptr: *const c_char,
    buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if tier_ptr.is_null() {
        return write_license_err(buf, buf_len, "tier required");
    }
    let tier = unsafe { CStr::from_ptr(tier_ptr) }
        .to_string_lossy()
        .into_owned();
    if !matches!(tier.as_str(), "monthly" | "annual" | "lifetime") {
        return write_license_err(buf, buf_len, "tier must be monthly, annual, or lifetime");
    }
    // Optional email — passed by the UI in post-sign-out flows so the
    // server can gate against an existing license + dedup the Stripe
    // customer object via customer_email. NULL is permitted (anonymous
    // first-purchase / token-authenticated path).
    let email = if email_ptr.is_null() {
        None
    } else {
        let s = unsafe { CStr::from_ptr(email_ptr) }
            .to_string_lossy()
            .into_owned();
        if s.is_empty() {
            None
        } else {
            Some(s)
        }
    };
    let token = license::load_license_file().ok().flatten();
    let server = licensing_server_url();
    let rt = match tokio::runtime::Runtime::new() {
        Ok(r) => r,
        Err(e) => return write_license_err(buf, buf_len, &format!("runtime: {}", e)),
    };
    // create_checkout now returns a richer JSON value:
    //   { ok: true, url: "..." }                        → 2xx (caller opens browser)
    //   { ok: false, status, error, current_tier?, requested_tier? } → 4xx/5xx
    // We forward as-is so the UI can decide the fallback path (e.g.
    // 409 with current_tier=annual → "send magic link instead").
    let json = match rt.block_on(license::create_checkout(
        &server,
        &tier,
        token.as_deref(),
        email.as_deref(),
    )) {
        Ok(v) => v,
        Err(e) => serde_json::json!({"ok": false, "error": format!("{}", e)}),
    };
    write_to_buf(&json.to_string(), buf, buf_len)
}

/// `GET /api/config` via FFI: are the paid plans on sale? Writes
/// `{ok, sales_open}` or `{ok:false, error}`. The host reads it once when
/// the licence page opens; closed shows "I'd buy this" instead of Buy.
///
/// # Safety
/// `buf` must point to at least `buf_len` bytes of writable memory.
#[no_mangle]
pub unsafe extern "C" fn dimmy_license_sales_open(buf: *mut c_char, buf_len: c_int) -> c_int {
    let server = licensing_server_url();
    let rt = match tokio::runtime::Runtime::new() {
        Ok(r) => r,
        Err(e) => return write_license_err(buf, buf_len, &format!("runtime: {}", e)),
    };
    let json = match rt.block_on(license::fetch_sales_open(&server)) {
        Ok(open) => serde_json::json!({"ok": true, "sales_open": open}),
        Err(e) => serde_json::json!({"ok": false, "error": format!("{}", e)}),
    };
    write_to_buf(&json.to_string(), buf, buf_len)
}

/// `POST /api/lead` (source `app_interest`) via FFI: the user wants
/// `tier` and asks to be written to when sales open. `contact_consent`
/// is the state of the dialog's checkbox (1 = ticked); the server
/// refuses the lead without it. Writes `{ok, error?}`.
///
/// # Safety
/// `tier_ptr` and `email_ptr` must be valid null-terminated UTF-8 C strings.
/// `buf` must point to at least `buf_len` bytes of writable memory.
#[no_mangle]
pub unsafe extern "C" fn dimmy_license_register_interest(
    tier_ptr: *const c_char,
    email_ptr: *const c_char,
    contact_consent: c_int,
    buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if tier_ptr.is_null() || email_ptr.is_null() {
        return write_license_err(buf, buf_len, "tier and email required");
    }
    let tier = unsafe { CStr::from_ptr(tier_ptr) }
        .to_string_lossy()
        .into_owned();
    let tier: &'static str = match tier.as_str() {
        "monthly" => "monthly",
        "annual" => "annual",
        "lifetime" => "lifetime",
        _ => return write_license_err(buf, buf_len, "tier must be monthly, annual, or lifetime"),
    };
    let email = unsafe { CStr::from_ptr(email_ptr) }
        .to_string_lossy()
        .trim()
        .to_lowercase();
    if !email.contains('@') {
        return write_license_err(buf, buf_len, "valid email required");
    }
    // The dictation language is the best hint for which language to
    // write in; the server keeps only the codes it knows (it, en).
    let locale = if is_initialized() {
        state()
            .language
            .lock()
            .map(|l| l.chars().take(2).collect::<String>())
            .ok()
    } else {
        None
    };
    let server = licensing_server_url();
    let rt = match tokio::runtime::Runtime::new() {
        Ok(r) => r,
        Err(e) => return write_license_err(buf, buf_len, &format!("runtime: {}", e)),
    };
    let json = match rt.block_on(license::register_interest(
        &server,
        tier,
        &email,
        locale.as_deref(),
        contact_consent == 1,
    )) {
        Ok(()) => {
            track(Event::LicenseInterestRegistered { tier });
            serde_json::json!({"ok": true})
        }
        Err(e) => serde_json::json!({"ok": false, "error": format!("{}", e)}),
    };
    write_to_buf(&json.to_string(), buf, buf_len)
}

/// `POST /api/plan-change { token, new_tier }` via FFI. Plan-change is
/// for switching between sub tiers (monthly ⇄ annual) via Stripe's
/// subscription update API — proration is handled server-side. Use
/// `dimmy_license_checkout_url` for first purchase or for upgrading a
/// sub to lifetime; this fn rejects "lifetime" with an error.
///
/// Writes JSON `{ok, error?}` to buf. On success the next
/// `dimmy_license_refresh` call picks up the new tier (the server's
/// customer.subscription.updated webhook updates D1 first).
///
/// # Safety
/// `new_tier_ptr` must be a valid null-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_license_plan_change(
    new_tier_ptr: *const c_char,
    buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if new_tier_ptr.is_null() {
        return write_license_err(buf, buf_len, "new_tier required");
    }
    let new_tier = unsafe { CStr::from_ptr(new_tier_ptr) }
        .to_string_lossy()
        .into_owned();
    if !matches!(new_tier.as_str(), "monthly" | "annual") {
        return write_license_err(
            buf,
            buf_len,
            "new_tier must be 'monthly' or 'annual' (lifetime via checkout)",
        );
    }
    let token = match license::load_license_file() {
        Ok(Some(t)) => t,
        Ok(None) => return write_license_err(buf, buf_len, "no license file"),
        Err(e) => return write_license_err(buf, buf_len, &format!("load: {}", e)),
    };
    let server = licensing_server_url();
    let rt = match tokio::runtime::Runtime::new() {
        Ok(r) => r,
        Err(e) => return write_license_err(buf, buf_len, &format!("runtime: {}", e)),
    };
    let json = match rt.block_on(license::change_plan(&server, &token, &new_tier)) {
        Ok(()) => serde_json::json!({"ok": true}),
        Err(e) => serde_json::json!({"ok": false, "error": format!("{}", e)}),
    };
    write_to_buf(&json.to_string(), buf, buf_len)
}

/// `POST /api/billing-portal { token }` via FFI. Reads token from disk;
/// trials and source-builds get an error from the server (only paid
/// licenses with a `stripe_customer_id` can manage subscriptions).
/// Writes JSON `{ok, url?, error?}` to buf.
#[no_mangle]
pub extern "C" fn dimmy_license_billing_portal_url(buf: *mut c_char, buf_len: c_int) -> c_int {
    let token = match license::load_license_file() {
        Ok(Some(t)) => t,
        Ok(None) => return write_license_err(buf, buf_len, "no license file"),
        Err(e) => return write_license_err(buf, buf_len, &format!("load: {}", e)),
    };
    let server = licensing_server_url();
    let rt = match tokio::runtime::Runtime::new() {
        Ok(r) => r,
        Err(e) => return write_license_err(buf, buf_len, &format!("runtime: {}", e)),
    };
    let json = match rt.block_on(license::billing_portal_url(&server, &token)) {
        Ok(url) if !url.is_empty() => serde_json::json!({"ok": true, "url": url}),
        Ok(_) => serde_json::json!({"ok": false, "error": "empty URL from server"}),
        Err(e) => serde_json::json!({"ok": false, "error": format!("{}", e)}),
    };
    write_to_buf(&json.to_string(), buf, buf_len)
}

/// `POST /api/devices/list { token }` via FFI. Reads token from disk,
/// returns JSON `{ok, license_id, tier, max_devices, devices: [...], error?}`.
#[no_mangle]
pub extern "C" fn dimmy_license_devices_list(buf: *mut c_char, buf_len: c_int) -> c_int {
    // Source / dev builds have no embedded pubkey AND no embedded server
    // URL; the URL falls back to http://localhost:8787 which obviously
    // isn't running for an end user, so the call surfaces a confusing
    // "connection refused localhost:8787" error in Settings → Devices.
    // Short-circuit here with a clear "licensing not configured" so the
    // UI can render an empty state instead of a network error.
    if license::EMBEDDED_PUBKEY_B64.is_empty() {
        return write_license_err(buf, buf_len, "licensing not configured in this build");
    }
    let token = match license::load_license_file() {
        Ok(Some(t)) => t,
        Ok(None) => return write_license_err(buf, buf_len, "no license file"),
        Err(e) => return write_license_err(buf, buf_len, &format!("load: {}", e)),
    };
    let server = licensing_server_url();
    let rt = match tokio::runtime::Runtime::new() {
        Ok(r) => r,
        Err(e) => return write_license_err(buf, buf_len, &format!("runtime: {}", e)),
    };
    let json = match rt.block_on(license::list_devices(&server, &token)) {
        Ok(r) => serde_json::json!({
            "ok": true,
            "license_id": r.license_id,
            "tier": r.tier,
            "max_devices": r.max_devices,
            "devices": r.devices,
        }),
        Err(e) => serde_json::json!({"ok": false, "error": format!("{}", e)}),
    };
    write_to_buf(&json.to_string(), buf, buf_len)
}

/// `POST /api/devices/deactivate { token, device_id? }` via FFI.
/// `device_id_ptr` may be null to self-deactivate (sign out the current device).
/// Writes JSON `{ok, error?}` to buf. On self-deactivate success, also clears
/// the local license file so the UI flips back to NotFound.
///
/// # Safety
/// `device_id_ptr` may be null. If non-null, must be a valid null-terminated
/// UTF-8 C string. `buf` must point to at least `buf_len` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_license_device_deactivate(
    device_id_ptr: *const c_char,
    buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    // Same source-build short-circuit as dimmy_license_devices_list —
    // skip the localhost HTTP attempt when there's no licensing server
    // configured for this build.
    if license::EMBEDDED_PUBKEY_B64.is_empty() {
        return write_license_err(buf, buf_len, "licensing not configured in this build");
    }
    let token = match license::load_license_file() {
        Ok(Some(t)) => t,
        Ok(None) => return write_license_err(buf, buf_len, "no license file"),
        Err(e) => return write_license_err(buf, buf_len, &format!("load: {}", e)),
    };
    let device_id = if device_id_ptr.is_null() {
        None
    } else {
        let s = unsafe { CStr::from_ptr(device_id_ptr) }
            .to_string_lossy()
            .into_owned();
        if s.trim().is_empty() {
            None
        } else {
            Some(s)
        }
    };
    let is_self = device_id.is_none();
    let server = licensing_server_url();
    let rt = match tokio::runtime::Runtime::new() {
        Ok(r) => r,
        Err(e) => return write_license_err(buf, buf_len, &format!("runtime: {}", e)),
    };
    let json = match rt.block_on(license::deactivate_device(
        &server,
        &token,
        device_id.as_deref(),
    )) {
        Ok(()) => {
            if is_self {
                if let Some(path) = license::license_path() {
                    let _ = std::fs::remove_file(&path);
                }
            }
            track(Event::LicenseDeviceDeactivated { is_self });
            serde_json::json!({"ok": true})
        }
        Err(e) => serde_json::json!({"ok": false, "error": format!("{}", e)}),
    };
    write_to_buf(&json.to_string(), buf, buf_len)
}

/// Capability check — does the active license carry the named scope?
/// Returns 1 = yes, 0 = no, -1 on null input. Source builds (no embedded
/// pubkey) report 1 for every scope.
///
/// # Safety
/// `scope_ptr` must be a valid null-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_license_has_scope(scope_ptr: *const c_char) -> c_int {
    if scope_ptr.is_null() {
        return -1;
    }
    let scope = unsafe { CStr::from_ptr(scope_ptr) }
        .to_string_lossy()
        .into_owned();
    if scope.is_empty() {
        return -1;
    }
    let granted = license::has_scope(&scope);
    if !granted {
        // Categorical scope name only — never the user. Match against the
        // known vocab; unknown scopes don't get logged so we can't blow up
        // PostHog cardinality with attacker-controlled strings.
        let categorical: Option<&'static str> = match scope.as_str() {
            "managed_stt" => Some("managed_stt"),
            "managed_llm" => Some("managed_llm"),
            "auto_update" => Some("auto_update"),
            "history_sync" => Some("history_sync"),
            "premium_styles" => Some("premium_styles"),
            _ => None,
        };
        if let Some(s) = categorical {
            track(Event::LicenseScopeDenied { scope: s });
        }
    }
    if granted {
        1
    } else {
        0
    }
}

/// Delete the on-disk license file. Useful for "Sign out" / dev reset.
/// Returns 0 on success (or no-op if missing), -1 on error.
#[no_mangle]
pub extern "C" fn dimmy_license_clear() -> c_int {
    let path = match license::license_path() {
        Some(p) => p,
        None => return -1,
    };
    if path.exists() && std::fs::remove_file(&path).is_err() {
        return -1;
    }
    0
}

// ═══════════════════════════════════════════════════════════════════════
// Test-only FFI — compiled ONLY when `--features test-ffi` is set.
// Never reaches release binaries. Used by integration tests in core/tests/.
// ═══════════════════════════════════════════════════════════════════════

/// Inject pre-recorded PCM samples directly into the audio buffer, bypassing
/// cpal entirely. After calling this, `dimmy_stop_recording` will process the
/// injected samples through the exact same pipeline (preprocess → STT → LLM)
/// as a real recording.
///
/// This is the Tier-1 hook for integration testing: deterministic audio in,
/// assertable transcript out, no microphone required.
///
/// # Safety
/// `samples_ptr` must be a valid pointer to `samples_len` contiguous `f32`
/// values. Callers guarantee this lifetime covers the duration of the call.
///
/// Returns 0 on success, -1 on null/empty input, -2 on mutex poisoning.
#[cfg(feature = "test-ffi")]
#[no_mangle]
pub unsafe extern "C" fn dimmy_inject_pcm_for_test(
    samples_ptr: *const f32,
    samples_len: c_int,
    sample_rate: u32,
) -> c_int {
    if samples_ptr.is_null() || samples_len <= 0 {
        return -1;
    }
    assert!(sample_rate > 0, "sample_rate must be positive");

    let slice = std::slice::from_raw_parts(samples_ptr, samples_len as usize);

    // Validate: all samples finite and in [-1.0, 1.0]. Reject bad test input
    // early — catches malformed fixtures before they poison the pipeline.
    for (i, &s) in slice.iter().enumerate() {
        assert!(s.is_finite(), "injected sample {} is not finite: {}", i, s);
        assert!(
            (-1.0..=1.0).contains(&s),
            "injected sample {} out of range: {}",
            i,
            s
        );
    }

    let st = state();

    if let Ok(mut sr) = st.audio_sample_rate.lock() {
        *sr = sample_rate;
    } else {
        return -2;
    }

    if let Ok(mut r) = st.recording.lock() {
        *r = true;
    } else {
        return -2;
    }

    if let Ok(mut b) = st.audio_buffer.lock() {
        b.clear();
        b.extend_from_slice(slice);
    } else {
        return -2;
    }

    0
}

// ── Call auto-detect singleton + FFI ────────────────────────────────

/// State machine for the audio-driven "is the user in a call?" detector.
/// Configured from AppState's `call_detect_*` fields each time the host
/// pushes a signal — that way the detector always reflects the latest
/// saved config without a separate apply step on init / set_config_json.
/// Bumped by every meeting start. `dimmy_meeting_stop` hands the shared
/// audio state back only if it is still the meeting that owns it.
/// Not the capture claim: that drops to 0 when the meeting worker lets go
/// (or dies), and the stop must still send the stream its Stop then.
static MEETING_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether a stopping meeting may still tear down the SHARED audio state
/// (stream Stop, `recording` flag, capture buffers).
///
/// Stop takes the meeting out of `MEETING` immediately, so the next one can
/// start while this one is still draining its transcriber — which is the
/// point: people go from one call straight into the next. But the teardown
/// that follows the drain touches state the NEW meeting now owns, and
/// `clear_capture_buffers` would wipe audio already recorded for it. Seconds
/// of a real meeting, gone, which is the one thing that can never be redone
/// (CLAUDE.md, THE AUDIO RULE). So a stop whose generation has been
/// superseded finalizes its own files and touches nothing shared.
fn stop_owns_shared_audio(stop_generation: u64, current_generation: u64) -> bool {
    stop_generation == current_generation
}

static CALL_DETECTOR: OnceLock<Mutex<crate::call_detector::CallDetectorState>> = OnceLock::new();

fn call_detector_lock() -> std::sync::MutexGuard<'static, crate::call_detector::CallDetectorState> {
    let m =
        CALL_DETECTOR.get_or_init(|| Mutex::new(crate::call_detector::CallDetectorState::new()));
    let mut g = m.lock().expect("call_detector mutex poisoned");
    if let Some(st) = GLOBAL_STATE.get() {
        let enabled = *st
            .call_detect_enabled
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let min_active = (*st
            .call_detect_min_active_secs
            .lock()
            .unwrap_or_else(|e| e.into_inner()))
        .max(1);
        let cooldown = (*st
            .call_detect_cooldown_secs
            .lock()
            .unwrap_or_else(|e| e.into_inner()))
        .max(1);
        let timeout_cd = (*st
            .call_detect_timeout_cooldown_secs
            .lock()
            .unwrap_or_else(|e| e.into_inner()))
        .max(1);
        let excluded: std::collections::HashSet<String> = st
            .call_detect_excluded_apps
            .lock()
            .map(|v| v.iter().cloned().collect())
            .unwrap_or_default();
        g.configure(enabled, min_active, cooldown, timeout_cd, excluded);
    }
    g
}

fn now_epoch_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Push one mic-in-use observation. Returns:
///   1 = call_detected event emitted on this call,
///   2 = call_ended event emitted on this call,
///   0 = no transition (suppressed / debouncing / unchanged),
///  -1 = malformed app_id ptr.
///
/// `mic_active` = 0/1. `app_id` = optional NUL-terminated lowercase
/// canonical id ("teams"/"zoom"/"slack"/"discord"/"webex") or NULL /
/// empty if the host could not infer a VoIP process. The detector
/// uses the app id (when present) for per-app cooldown + exclusion
/// list lookups; absent ids fall back to a single global cooldown
/// slot so a generic "mic in use" doesn't spam the user.
///
/// # Safety
/// `app_id` must be NULL or a valid null-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_call_signal(mic_active: c_int, app_id: *const c_char) -> c_int {
    let app: Option<String> = if app_id.is_null() {
        None
    } else {
        match CStr::from_ptr(app_id).to_str() {
            Ok(s) if !s.trim().is_empty() => Some(s.trim().to_lowercase()),
            Ok(_) => None,
            Err(_) => return -1,
        }
    };

    let is_meeting_active = MEETING.lock().map(|g| g.is_some()).unwrap_or(false);
    let now = now_epoch_secs();

    // Both hosts send mic_active = 0 on every tick while Dimmy itself is
    // capturing, so the pill cannot trigger on its own microphone. That zero
    // says nothing about whether somebody else's call ended, and reading it
    // as such let a ten-second dictation lift the hold on a live call.
    let we_are_capturing = try_state()
        .and_then(|st| st.recording.lock().ok().map(|r| *r))
        .unwrap_or(false);

    let outcome = {
        let mut g = call_detector_lock();
        g.set_mic_free_is_evidence(!we_are_capturing);
        g.signal(mic_active != 0, app, is_meeting_active, now)
    };

    use crate::call_detector::CallSignalOutcome;
    // One line per decision, so "why did it record before I joined" and "why
    // is there a four-second meeting" can be answered from dimmy.log. The app
    // id is a category ("teams") or an app name, never user content.
    let who = |app: &Option<String>| app.clone().unwrap_or_else(|| "<unknown app>".into());
    match &outcome {
        CallSignalOutcome::Detected { app, since_seconds } => log(&format!(
            "[CallDetect] call detected: {} (microphone held {} s)",
            who(app),
            since_seconds
        )),
        CallSignalOutcome::DetectedPreexisting { app, .. } => log(&format!(
            "[CallDetect] call already under way when first seen: {} — offer only",
            who(app)
        )),
        CallSignalOutcome::Ended { app } => log(&format!("[CallDetect] call ended: {}", who(app))),
        CallSignalOutcome::StopSuggested { app, .. } => log(&format!(
            "[CallDetect] stop suggested: {} released the microphone",
            who(app)
        )),
        _ => {}
    }
    match outcome {
        CallSignalOutcome::Detected { app, since_seconds } => {
            let payload = serde_json::json!({
                "app": app,
                "since_seconds": since_seconds,
            })
            .to_string();
            emit_event("call_detected", &payload);
            1
        }
        CallSignalOutcome::DetectedPreexisting { app, since_seconds } => {
            // A separate event name, not a flag on call_detected: a host that
            // does not know about this case ignores an unknown event and
            // keeps behaving as it did, whereas an unread flag would have it
            // auto-record a call it must not touch.
            let payload = serde_json::json!({
                "app": app,
                "since_seconds": since_seconds,
            })
            .to_string();
            emit_event("call_detected_preexisting", &payload);
            1
        }
        CallSignalOutcome::Ended { app } => {
            let payload = serde_json::json!({ "app": app }).to_string();
            emit_event("call_ended", &payload);
            2
        }
        CallSignalOutcome::StopSuggested {
            app,
            inactive_for_secs,
        } => {
            let payload = serde_json::json!({
                "app": app,
                "inactive_for_secs": inactive_for_secs,
                "reason": "call_ended",
            })
            .to_string();
            emit_event("meeting.stop_suggested", &payload);
            3
        }
        // Said once per hold, not once per 250 ms tick. Everything else
        // about a hold is silent by design — no event, no popup — and
        // silent state nobody can see is how "why didn't it record?"
        // becomes an afternoon of guessing.
        CallSignalOutcome::Suppressed(crate::call_detector::SuppressionReason::StoppedByUser(
            app,
        )) => {
            if !HELD_LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                let who = if app.is_empty() { "this call" } else { &app };
                log(&format!(
                    "[CallDetect] auto-start held for {who}: you stopped this recording by hand — \
                     waiting for the call to end"
                ));
            }
            0
        }
        CallSignalOutcome::Suppressed(_) | CallSignalOutcome::NoChange => {
            HELD_LOGGED.store(false, std::sync::atomic::Ordering::Relaxed);
            0
        }
    }
}

/// One log line per hold, not one per tick.
static HELD_LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Push one system-audio activity observation. `sys_active` = 1 iff
/// the call's render-side audio is currently emitting (WASAPI render
/// session for the whitelisted app peak-meter > floor). Calling this
/// switches the stop-suggestion gate to AND-with-sys mode for this
/// process — once enabled, BOTH mic and sys must be silent past their
/// respective thresholds (5 s each by default) before the meeting
/// stop popup is offered. Hosts that never call this stay in mic-only
/// mode (Mac today).
///
/// Return: 0 / 3 (`meeting.stop_suggested` emitted) / -1 (bad app_id).
///
/// # Safety
/// `app_id` must be NULL or a valid null-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_call_signal_sys(sys_active: c_int, app_id: *const c_char) -> c_int {
    // app_id is accepted for parity with `dimmy_call_signal` (host can
    // pass the same id it uses on the mic side); we don't use it on
    // the sys path because the detection identity is owned by the
    // mic-side state machine. Validate the encoding so callers can't
    // smuggle invalid UTF-8 in.
    if !app_id.is_null() && CStr::from_ptr(app_id).to_str().is_err() {
        return -1;
    }
    let is_meeting_active = MEETING.lock().map(|g| g.is_some()).unwrap_or(false);
    let now = now_epoch_secs();
    let outcome = {
        let mut g = call_detector_lock();
        g.signal_sys(sys_active != 0, is_meeting_active, now)
    };
    use crate::call_detector::CallSignalOutcome;
    match outcome {
        CallSignalOutcome::StopSuggested {
            app,
            inactive_for_secs,
        } => {
            let payload = serde_json::json!({
                "app": app,
                "inactive_for_secs": inactive_for_secs,
                "reason": "call_ended",
            })
            .to_string();
            emit_event("meeting.stop_suggested", &payload);
            3
        }
        _ => 0,
    }
}

/// Tell the detector whether the host is deterministically watching a
/// meeting-origin process (a detected call app). While set to 1, the
/// silence-based stop-suggestion is suppressed and only
/// `dimmy_call_signal_session_ended` decides when to offer "stop recording" —
/// this stops the silence heuristic from re-nagging "the call ended" on a
/// live call's quiet stretches (the 15-popups-per-meeting bug). Pass 1 when
/// binding/adopting an origin pid, 0 when clearing it. `dimmy_meeting_stop`
/// also clears it via `meeting_stopped()`. Returns 0.
#[no_mangle]
pub extern "C" fn dimmy_call_set_tracked_origin(tracked: c_int) -> c_int {
    let mut g = call_detector_lock();
    g.set_tracked_origin(tracked != 0);
    0
}

/// Authoritative "call ended" signal — host has positive evidence
/// the originating WASAPI session disappeared from the active
/// capture-session set. Bypasses the amplitude-based silence
/// thresholds entirely and fires `meeting.stop_suggested` (rc=3)
/// immediately, gated only by the same one-shot + KeepRecording
/// cooldown guards the silence path enforces.
///
/// Returns 3 / 0 (no state change — meeting wasn't ours / already
/// fired / cooldown active).
///
/// # Safety
///
/// Takes no pointer arguments and reads / writes only globally-owned
/// `Mutex`-guarded state (`MEETING`, `call_detector_lock()`). Safe to
/// call from any thread once `dimmy_init` has run; callers must NOT
/// invoke it concurrently with `dimmy_shutdown`.
#[no_mangle]
pub unsafe extern "C" fn dimmy_call_signal_session_ended() -> c_int {
    let is_meeting_active = MEETING.lock().map(|g| g.is_some()).unwrap_or(false);
    let now = now_epoch_secs();
    let outcome = {
        let mut g = call_detector_lock();
        g.signal_call_session_ended(is_meeting_active, now)
    };
    use crate::call_detector::CallSignalOutcome;
    match outcome {
        CallSignalOutcome::StopSuggested {
            app,
            inactive_for_secs,
        } => {
            let payload = serde_json::json!({
                "app": app,
                "inactive_for_secs": inactive_for_secs,
                "reason": "session_ended",
            })
            .to_string();
            emit_event("meeting.stop_suggested", &payload);
            3
        }
        _ => 0,
    }
}

/// Arm the stop-suggestion path for a meeting started OUTSIDE the
/// "Record now" nudge (manual start from the meeting window / pill) while
/// a call is detected by the host. Without this the call detector's
/// `recording_active_from_us` stays false and `signal_call_session_ended`
/// returns NoChange, so closing the call never suggests stop for a
/// manually-started meeting. Idempotent; returns 1.
#[no_mangle]
pub extern "C" fn dimmy_call_meeting_started_external() -> c_int {
    let mut g = call_detector_lock();
    g.meeting_started_external();
    1
}

/// Connected media sockets (RTP over UDP, not DNS/mDNS/QUIC) of the app the
/// process `pid` belongs to, across all its helper processes: whether the
/// call is still connected after the app let go of its audio. Returns the
/// count, or -1 when it cannot be read (not macOS, lsof failed or timed
/// out). Blocks up to 5 s: call it off the main thread. See call_media.rs.
#[no_mangle]
pub extern "C" fn dimmy_call_live_media(pid: c_int) -> c_int {
    if pid <= 0 {
        return -1;
    }
    match crate::call_media::live_media_sockets(pid) {
        Some(n) => c_int::try_from(n).unwrap_or(c_int::MAX),
        None => -1,
    }
}

/// Whether to end a meeting whose call app released its audio
/// `released_for_secs` ago. `media_now` is `dimmy_call_live_media`'s
/// result (-1 = unknown); `saw_media` is 1 when this call ever showed a
/// media socket. Returns 0 = keep recording, 1 = the call is over,
/// 2 = no evidence yet: ask again after `*out_recheck_secs` seconds.
///
/// # Safety
/// `out_recheck_secs` must be null or point to a writable f64.
#[no_mangle]
pub unsafe extern "C" fn dimmy_call_end_verdict(
    released_for_secs: f64,
    media_now: c_int,
    saw_media: c_int,
    out_recheck_secs: *mut f64,
) -> c_int {
    let released = if released_for_secs.is_finite() {
        released_for_secs.max(0.0)
    } else {
        0.0
    };
    let media = usize::try_from(media_now).ok();
    match crate::call_media::end_verdict(released, media, saw_media != 0) {
        crate::call_media::EndVerdict::Stay => 0,
        crate::call_media::EndVerdict::End => 1,
        crate::call_media::EndVerdict::RecheckIn(secs) => {
            if !out_recheck_secs.is_null() {
                unsafe { *out_recheck_secs = secs };
            }
            2
        }
    }
}

/// Record the user's response to a call-detected nudge.
/// `response` ∈ {"record_now","not_now","never","timeout"}.
/// On "never" with a non-empty app_id the exclusion list is persisted
/// to disk via the AppState + save_config_file round-trip so the
/// decision survives restarts. Returns 0 / -1 (null) / -2 (unknown
/// response string).
///
/// # Safety
/// `app_id` must be NULL or a valid null-terminated UTF-8 C string.
/// `response` must be a valid null-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_call_signal_response(
    app_id: *const c_char,
    response: *const c_char,
) -> c_int {
    if response.is_null() {
        return -1;
    }
    let resp_str = match CStr::from_ptr(response).to_str() {
        Ok(s) => s,
        Err(_) => return -1,
    };
    use crate::call_detector::NudgeResponse;
    let resp = match resp_str {
        "record_now" => NudgeResponse::RecordNow,
        "not_now" => NudgeResponse::NotNow,
        "never" => NudgeResponse::Never,
        "timeout" => NudgeResponse::Timeout,
        "stop_and_recap" => NudgeResponse::StopAndRecap,
        "keep_recording" => NudgeResponse::KeepRecording,
        "stop_timeout" => NudgeResponse::StopTimeout,
        "record_aborted" => NudgeResponse::RecordAborted,
        _ => return -2,
    };
    let app: Option<String> = if app_id.is_null() {
        None
    } else {
        match CStr::from_ptr(app_id).to_str() {
            Ok(s) if !s.trim().is_empty() => Some(s.trim().to_lowercase()),
            _ => None,
        }
    };

    let persist_excluded = matches!(resp, NudgeResponse::Never) && app.is_some();
    if persist_excluded {
        if let Some(a) = app.as_ref() {
            if let Some(st) = GLOBAL_STATE.get() {
                if let Ok(mut list) = st.call_detect_excluded_apps.lock() {
                    if !list.contains(a) {
                        list.push(a.clone());
                    }
                }
                if let Ok(cfg) = crate::snapshot_config(st) {
                    save_config_file(&cfg);
                }
            }
        }
    }

    let now = now_epoch_secs();
    let mut g = call_detector_lock();
    g.record_response(app, resp, now);
    0
}

/// The OPERATING SYSTEM says nobody is holding the microphone.
///
/// Different in kind from `dimmy_call_signal(0, ...)`, which means "I saw no
/// capture sessions" - an inference, and one the detector was written to
/// second-guess, because an app can drop and retake the device inside a
/// second. This is a fact, and it answers the only question the hold after a
/// stop ever asked: was the microphone genuinely free in between. A host that
/// has no such fact simply never calls this and keeps the old interval.
///
/// Windows reads it from CapabilityAccessManager, the same source as the
/// privacy indicator in the tray.
#[no_mangle]
pub extern "C" fn dimmy_call_mic_confirmed_free() -> c_int {
    call_detector_lock().note_mic_confirmed_free();
    0
}

/// Write a JSON snapshot of the detector's runtime state to `out`.
/// Surfaces enabled flag, excluded apps, active cooldowns (per app
/// with seconds remaining), mic-active status, current_app, debounce
/// position. Used by the Settings UI to render the "Auto-detect"
/// section without polling individual fields.
///
/// # Safety
/// `out` must point to a writable buffer of at least `out_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_call_detector_state(out: *mut c_char, out_len: c_int) -> c_int {
    let now = now_epoch_secs();
    let json = {
        let g = call_detector_lock();
        g.state_snapshot(now).to_string()
    };
    write_to_buf(&json, out, out_len)
}

// ── Telegram inbox source ───────────────────────────────────────────────
// User-account MTProto client (grammers). All entries exist regardless of the
// `telegram` cargo feature so the C ABI is stable; when the feature is off the
// impls return -100 ("not compiled"). Runtime is also gated by
// `telegram_enabled` + the user connecting — enabling the feature alone is
// inert. The worker downloads shared Saved-Messages audio and hands the host a
// path via the `telegram_audio` event; the host runs its existing file-load
// transcribe + recap pipeline. See core/src/telegram.rs.

/// Start (enabled != 0) or stop (0) the Telegram worker. Idempotent.
#[no_mangle]
pub extern "C" fn dimmy_telegram_set_enabled(enabled: c_int) {
    crate::telegram::set_enabled(enabled != 0);
}

/// Begin login: request a code for `phone` (E.164, e.g. "+3934..."). The
/// worker emits `telegram_state {phase:"wait_code"}` on success. 0 ok / -1 arg.
///
/// # Safety
/// `phone_ptr` must be a valid NUL-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_telegram_start_login(phone_ptr: *const c_char) -> c_int {
    if phone_ptr.is_null() {
        return -1;
    }
    let phone = match CStr::from_ptr(phone_ptr).to_str() {
        Ok(s) => s,
        Err(_) => return -1,
    };
    crate::telegram::start_login(phone)
}

/// Begin QR login. The worker emits `telegram_qr {size, modules, expires_in}`
/// and `telegram_state {phase:"wait_qr"}`, refreshing the code until another
/// device approves it. 0 queued / -1 channel / -100 not compiled.
#[no_mangle]
pub extern "C" fn dimmy_telegram_start_qr_login() -> c_int {
    crate::telegram::start_qr_login()
}

/// Abandon a login in progress (code, QR or 2FA). Emits
/// `telegram_state {phase:"logged_out"}`. 0 / -1 / -100.
#[no_mangle]
pub extern "C" fn dimmy_telegram_cancel_login() -> c_int {
    crate::telegram::cancel_login()
}

/// Submit the login code. On success emits `telegram_state {phase:"connected"}`
/// or, if 2FA is on, `{phase:"wait_password"}`.
///
/// # Safety
/// `code_ptr` must be a valid NUL-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_telegram_submit_code(code_ptr: *const c_char) -> c_int {
    if code_ptr.is_null() {
        return -1;
    }
    let code = match CStr::from_ptr(code_ptr).to_str() {
        Ok(s) => s,
        Err(_) => return -1,
    };
    crate::telegram::submit_code(code)
}

/// Submit the 2FA cloud password (only after `phase:"wait_password"`).
///
/// # Safety
/// `pw_ptr` must be a valid NUL-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_telegram_submit_password(pw_ptr: *const c_char) -> c_int {
    if pw_ptr.is_null() {
        return -1;
    }
    let pw = match CStr::from_ptr(pw_ptr).to_str() {
        Ok(s) => s,
        Err(_) => return -1,
    };
    crate::telegram::submit_password(pw)
}

/// Log the account out, delete the local session, and clear pending.
#[no_mangle]
pub extern "C" fn dimmy_telegram_logout() -> c_int {
    crate::telegram::logout()
}

/// Download + emit a pending audio (`telegram_audio {path}`) so the host can
/// transcribe it. Call after the user accepts a `telegram_pending` prompt.
#[no_mangle]
pub extern "C" fn dimmy_telegram_process(msg_id: c_int) -> c_int {
    crate::telegram::process(msg_id)
}

/// Drop a pending audio without processing (marks it handled so it won't
/// re-appear on the next launch).
#[no_mangle]
pub extern "C" fn dimmy_telegram_dismiss(msg_id: c_int) -> c_int {
    crate::telegram::dismiss(msg_id)
}

/// Mark an audio as fully processed (host calls this after transcription
/// completes) so it isn't re-offered on the next launch.
#[no_mangle]
pub extern "C" fn dimmy_telegram_mark_processed(msg_id: c_int) -> c_int {
    crate::telegram::mark_processed(msg_id)
}

/// Reply to a Telegram audio inside Saved Messages, so the person who sent it
/// from their phone learns what happened there rather than only on the
/// computer. 0 queued / -1 bad arg or channel / -100 not compiled.
///
/// # Safety
/// `text_ptr` must be a valid NUL-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn dimmy_telegram_reply(msg_id: c_int, text_ptr: *const c_char) -> c_int {
    if text_ptr.is_null() {
        return -1;
    }
    let text = match CStr::from_ptr(text_ptr).to_str() {
        Ok(s) => s,
        Err(_) => return -1,
    };
    crate::telegram::reply(msg_id, text)
}

/// Current status as JSON: `{compiled, has_credentials, phase, account, pending}`.
///
/// # Safety
/// `out_buf` must be a writable buffer of `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_telegram_status(out_buf: *mut c_char, buf_len: c_int) -> c_int {
    write_to_buf(&crate::telegram::status_json(), out_buf, buf_len)
}

/// Pending audio list as a JSON array of `{msg_id, filename, date, size}`.
///
/// # Safety
/// `out_buf` must be a writable buffer of `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_telegram_pending(out_buf: *mut c_char, buf_len: c_int) -> c_int {
    write_to_buf(&crate::telegram::list_pending_json(), out_buf, buf_len)
}

/// A meeting track on disk: `<base>.ogg` first (current meetings), then `.wav`
/// (older ones), then the containers a loaded file or a Telegram audio arrives
/// in. The Mac file-load bridge keeps the source's own extension, so
/// `audio.m4a` has to be found here as well as in the host; Symphonia decodes
/// all of them.
pub(crate) fn resolve_meeting_track(dir: &std::path::Path, base: &str) -> Option<String> {
    crate::meeting::TRACK_EXTENSIONS
        .iter()
        .map(|ext| dir.join(format!("{base}.{ext}")))
        .find(|p| p.exists())
        .map(|p| p.to_string_lossy().to_string())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serial_test::serial;
    use std::ffi::c_char;

    #[test]
    #[serial]
    fn live_text_from_an_older_dictation_is_dropped() {
        use std::sync::atomic::Ordering::SeqCst;
        let gen = DICTATION_GEN.fetch_add(1, SeqCst) + 1;
        assert!(dictation_is_current(gen));
        // A cancel, or the next dictation, moves the number on.
        DICTATION_GEN.fetch_add(1, SeqCst);
        assert!(!dictation_is_current(gen));
        // Nothing left in the slot: retiring is a no-op, not a panic.
        retire_streamer();
    }

    #[test]
    fn init_warms_the_dictation_backend_only_when_dictation_is_local() {
        assert_eq!(local_stt_to_warm("local", "parakeet"), Some("parakeet"));
        assert_eq!(local_stt_to_warm("local", "whisper"), Some("whisper"));
        assert_eq!(local_stt_to_warm("local", "qwen"), Some("qwen"));
        assert_eq!(local_stt_to_warm("local", "whistle"), Some("whistle"));
        // An empty backend means whisper everywhere else in the core.
        assert_eq!(local_stt_to_warm("local", ""), Some("whisper"));
        // Nemotron builds its recognizer per session and frees it after 10 min idle.
        assert_eq!(local_stt_to_warm("local", "nemotron"), None);
        assert_eq!(local_stt_to_warm("cloud", "parakeet"), None);
    }

    // ── back-to-back meetings ────────────────────────────────────

    #[test]
    fn a_superseded_stop_keeps_its_hands_off_the_shared_audio() {
        // Nobody started anything while we drained: ours to tear down.
        assert!(stop_owns_shared_audio(7, 7));
        // The next call already started recording: its audio is not ours
        // to clear, and clearing it would lose real recorded speech.
        assert!(!stop_owns_shared_audio(7, 8));
    }

    // ── file load → history ──────────────────────────────────────

    #[test]
    fn auto_detect_file_load_saves_to_history_without_panicking() {
        // Auto-detect is an empty language. The file path transcribed a
        // 12-minute Telegram voice note, then aborted the whole app on
        // history.save()'s empty-language assert.
        assert_eq!(history_language(""), "auto");
        assert_eq!(history_language("  "), "auto");
        assert_eq!(history_language("it"), "it");

        let store = crate::history::HistoryStore::new(std::path::Path::new(":memory:")).unwrap();
        store
            .save("ciao a tutti", history_language(""), 728.2)
            .unwrap();
    }

    // ── model downloads ──────────────────────────────────────────

    #[test]
    fn one_download_slot_per_model_file() {
        let a = model_download_slot("ggml-large-v3-q8_0.bin");
        let b = model_download_slot("ggml-large-v3-q8_0.bin");
        assert!(Arc::ptr_eq(&a, &b), "same file must share one slot");
        let other = model_download_slot("ggml-tiny-q8_0.bin");
        assert!(
            !Arc::ptr_eq(&a, &other),
            "different files must not block each other"
        );
    }

    // ── meeting track resolution ─────────────────────────────────

    #[test]
    fn a_loaded_m4a_is_found_as_a_meeting_track() {
        let dir = std::env::temp_dir().join(format!("dimmy_track_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("audio.m4a"), b"").unwrap();
        let got = resolve_meeting_track(&dir, "audio").expect("m4a found");
        assert!(got.ends_with("audio.m4a"), "{got}");
        // A recorded format still wins when both exist.
        std::fs::write(dir.join("audio.wav"), b"").unwrap();
        let got = resolve_meeting_track(&dir, "audio").expect("wav found");
        assert!(got.ends_with("audio.wav"), "{got}");
        assert!(resolve_meeting_track(&dir, "audio_system").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── realtime engine model selection ──────────────────────────

    #[test]
    fn realtime_model_honours_an_explicit_live_model() {
        for m in ["gpt-live-transcribe", "gpt-live-transcribe-2026-07-31"] {
            assert_eq!(realtime_model_for(m), m, "{m} should be used as-is");
        }
        assert_eq!(
            realtime_model_for("  gpt-live-transcribe "),
            "gpt-live-transcribe",
            "surrounding whitespace must not defeat the match"
        );
    }

    #[test]
    fn realtime_model_ignores_the_batch_stt_pick() {
        // The STT dropdown chooses the BATCH model. Handing a batch model to
        // the realtime socket is not an error the server reports: it accepts
        // the session, creates turns, and leaves every `transcript` null. So
        // the batch pick must never reach this endpoint.
        for m in [
            "gpt-transcribe",
            "gpt-4o-transcribe",
            "gpt-4o-mini-transcribe",
            "whisper-1",
            "",
            "   ",
        ] {
            assert_eq!(
                realtime_model_for(m),
                "gpt-live-transcribe",
                "{m:?} is a batch pick and must resolve to the live model"
            );
        }
    }

    // ── categorize_llm_error_to_rc tests ─────────────────────────
    //
    // Burned 2026-05-14: a recap_model_override of "gemini-3.1-pro"
    // with llm_api_url=anthropic.com produced a 404 + body
    // `{"error":{"type":"not_found_error","message":"model: gemini-3.1-pro"}}`
    // — the old dispatch returned generic rc=-3 and the UI rendered
    // "recap failed (rc=-3)" with no actionable hint. The fix
    // categorises the error so the UI can render
    // "Recap model X not supported by configured provider. Open
    // Settings → Recap to fix." Pin each branch.

    use crate::error::LlmError;

    // ── streaming waveform peaks (bounded memory) ────────────────
    //
    // Burned 2026-06-24: opening a 60-min meeting in the Done view aborted
    // the whole process (fastfail 7) — `dimmy_compute_audio_peaks` fully
    // decoded the ~1.4 GB PCM track via `decode_via_symphonia`, and the
    // doubling-realloc spike OOM'd under memory pressure. The streaming path
    // (`compute_peaks_streaming`) folds the decode into a bounded envelope
    // and re-buckets it via `rebucket_envelope`. The decode loop is verified
    // on real meeting .ogg files (tests/repro_peaks_crash.rs, env-gated);
    // here we pin the index-math of the re-bucketing, which is the
    // off-by-one-prone part.
    #[test]
    fn rebucket_envelope_shapes_and_bounds() {
        // Exact divisor: 8 cells → 4 buckets, each bucket = max of 2 cells.
        let env = [0.1, 0.2, 0.9, 0.3, 0.4, 0.5, 0.05, 0.6];
        let p = rebucket_envelope(&env, 4);
        assert_eq!(p, vec![0.2, 0.9, 0.5, 0.6]);

        // More buckets than cells: every bucket maps to a valid cell, no
        // panic, output length == buckets, values clamped to [0,1].
        let few = [0.25, 1.7]; // 1.7 must clamp to 1.0
        let p = rebucket_envelope(&few, 5);
        assert_eq!(p.len(), 5);
        for &v in &p {
            assert!((0.0..=1.0).contains(&v), "out of range: {v}");
        }
        assert!(p.iter().any(|&v| (v - 1.0).abs() < 1e-6), "clamp to 1.0");

        // Empty envelope → all-zero, length == buckets (never panics).
        assert_eq!(rebucket_envelope(&[], 3), vec![0.0, 0.0, 0.0]);

        // Single bucket → global max.
        assert_eq!(rebucket_envelope(&[0.1, 0.7, 0.3], 1), vec![0.7]);
    }

    #[test]
    fn categorize_404_model_not_found_returns_minus_5() {
        // The exact body shape Anthropic returned for the
        // 2026-05-14 incident.
        let e = LlmError::Api {
            status: 404,
            body: r#"{"type":"error","error":{"type":"not_found_error","message":"model: gemini-3.1-pro"},"request_id":"req_..."}"#.to_string(),
        };
        assert_eq!(categorize_llm_error_to_rc(&e), -5);
    }

    #[test]
    fn categorize_404_without_model_substring_returns_generic_minus_3() {
        let e = LlmError::Api {
            status: 404,
            body: "Not Found".to_string(),
        };
        assert_eq!(categorize_llm_error_to_rc(&e), -3);
    }

    #[test]
    fn categorize_401_403_auth_returns_minus_6() {
        for status in [401u16, 403] {
            let e = LlmError::Api {
                status,
                body: "Unauthorized".into(),
            };
            assert_eq!(
                categorize_llm_error_to_rc(&e),
                -6,
                "status {} should map to -6",
                status
            );
        }
    }

    #[test]
    fn categorize_429_rate_limit_returns_minus_7() {
        let e = LlmError::Api {
            status: 429,
            body: "Too Many Requests".into(),
        };
        assert_eq!(categorize_llm_error_to_rc(&e), -7);
    }

    #[test]
    fn categorize_5xx_returns_generic_minus_3() {
        for status in [500u16, 502, 503, 504] {
            let e = LlmError::Api {
                status,
                body: "server".into(),
            };
            assert_eq!(categorize_llm_error_to_rc(&e), -3, "status {}", status);
        }
    }

    #[test]
    fn categorize_network_returns_minus_8() {
        let e = LlmError::Network("connection refused".into());
        assert_eq!(categorize_llm_error_to_rc(&e), -8);
    }

    #[test]
    fn categorize_no_api_key_returns_minus_6() {
        // Treat NoApiKey as "auth issue" — same rc as 401/403 so
        // the Win UI can render a single "fix your key" message.
        let e = LlmError::NoApiKey("groq".into());
        assert_eq!(categorize_llm_error_to_rc(&e), -6);
    }

    /// A local model that does not fit in VRAM is not an HTTP failure.
    ///
    /// The local branch returned -3 for every error, and the hosts read
    /// -3 as "LLM HTTP call failed — provider returned an unexpected
    /// error". A user whose GPU was 200 MB short was told to look at
    /// their provider. Reproduced 2026-09-06 with Qwen 3 4B on a 4 GB
    /// card the desktop had already half-filled.
    #[test]
    fn a_local_out_of_memory_is_not_reported_as_an_http_error() {
        for msg in [
            "failed to load LLM model: null result from llama cpp",
            "context creation failed (…) — the GPU cannot fit this model",
            "unable to allocate Vulkan0 buffer",
        ] {
            assert_eq!(
                local_failure_rc(msg),
                -12,
                "should read as out-of-VRAM, not as a provider error: {msg}"
            );
        }
    }

    /// Anything we cannot attribute to memory stays generic rather than
    /// claiming a cause we did not establish.
    #[test]
    fn an_unrecognised_local_failure_stays_generic() {
        assert_eq!(
            local_failure_rc("LLM cache lock poisoned: PoisonError"),
            -13
        );
        assert_ne!(
            local_failure_rc("chat msg system: invalid utf-8"),
            -3,
            "-3 is the cloud HTTP code; the local path must never return it"
        );
    }

    #[test]
    fn categorize_local_model_returns_minus_4() {
        let e = LlmError::LocalModel("model file not found".into());
        assert_eq!(categorize_llm_error_to_rc(&e), -4);
    }

    /// SECURITY guard: the body field of LlmError::Api can contain
    /// the user's prompt echoed back. Categorisation must NEVER
    /// surface the body — only the categorical rc. This test
    /// asserts the function returns a plain integer (no body
    /// content can possibly leak via the rc).
    #[test]
    fn categorize_never_leaks_body_text_via_return() {
        let secret = "MY-SECRET-TRANSCRIPT-CONTENT";
        let e = LlmError::Api {
            status: 404,
            body: format!(r#"{{"error":"model:{}"}}"#, secret),
        };
        let rc = categorize_llm_error_to_rc(&e);
        // rc is a plain integer; if it were a string buffer, this
        // assertion would catch the leak. The test exists to fail
        // visibly if a future refactor changes the return type to
        // include the body in any form.
        assert!(rc.abs() < 100, "rc must be a small integer, got {}", rc);
    }

    // ── parse_recap_override tests ──────────────────────────────────

    #[test]
    fn parse_recap_override_local_prefix() {
        let (provider, model) = parse_recap_override("local:gemma-4-E4B-it-Q4_K_M.gguf");
        assert_eq!(provider, "local");
        assert_eq!(model, "gemma-4-E4B-it-Q4_K_M.gguf");
    }

    #[test]
    fn parse_recap_override_cloud_prefix() {
        let (provider, model) = parse_recap_override("cloud:claude-opus-4-7");
        assert_eq!(provider, "cloud");
        assert_eq!(model, "claude-opus-4-7");
    }

    #[test]
    fn parse_recap_override_bare_treated_as_cloud_legacy() {
        // A pre-prefix `recap_model_override` value — has to keep
        // working when the local-recap feature ships, otherwise
        // every Mac/Win install that already picked Opus 4.7 from
        // the dropdown silently switches to local Gemma on upgrade.
        let (provider, model) = parse_recap_override("claude-opus-4-7");
        assert_eq!(provider, "cloud");
        assert_eq!(model, "claude-opus-4-7");
    }

    #[test]
    fn parse_recap_override_empty_falls_back() {
        let (provider, model) = parse_recap_override("");
        assert_eq!(provider, "");
        assert_eq!(model, "");
    }

    #[test]
    fn parse_recap_override_local_prefix_stripped_cleanly() {
        // Make sure we don't accidentally leak the prefix into the
        // filename — `local:gemma-…` must become `gemma-…`, not
        // `:gemma-…` or `local:gemma-…`.
        let (_, model) = parse_recap_override("local:foo.gguf");
        assert!(!model.starts_with(':'), "leading colon leaked: {}", model);
        assert!(!model.starts_with("local"), "prefix leaked: {}", model);
    }

    #[test]
    fn parse_recap_override_unknown_prefix_treated_as_bare_cloud() {
        // A future-prefix we don't recognise yet (`auto:`, `xyz:`)
        // shouldn't crash — it falls through to the bare-string
        // path and is treated as a (probably bogus) cloud model id.
        // The cloud branch downstream handles the bogus id with
        // its existing HTTP-error rc.
        let (provider, model) = parse_recap_override("xyz:something");
        assert_eq!(provider, "cloud");
        assert_eq!(model, "xyz:something");
    }

    // ── resolve_live_final (work-loss guard) tests ──────────────────

    #[test]
    fn live_final_uses_nonempty_streaming() {
        // The happy path: Deepgram streaming produced text live → it wins.
        let r = resolve_live_final(Some("hello world".into()), None);
        assert_eq!(r.as_deref(), Some("hello world"));
    }

    #[test]
    fn live_final_empty_streaming_falls_back_to_batch() {
        // Work-loss guard: an empty streaming result (WS dropped / auth
        // failure) must NOT win — returning None tells the caller to run a
        // batch pass on the buffered audio instead of discarding it.
        assert_eq!(resolve_live_final(Some(String::new()), None), None);
        assert_eq!(resolve_live_final(Some("   ".into()), None), None);
        assert_eq!(resolve_live_final(Some("\n\t ".into()), None), None);
    }

    #[test]
    fn live_final_uses_nonempty_chunked_when_no_streaming() {
        let r = resolve_live_final(None, Some("chunked text".into()));
        assert_eq!(r.as_deref(), Some("chunked text"));
    }

    #[test]
    fn live_final_empty_chunked_falls_back_to_batch() {
        assert_eq!(resolve_live_final(None, Some("  ".into())), None);
    }

    #[test]
    fn live_final_none_when_no_live_workers() {
        // No streaming, no chunked — the pure-batch dictation path.
        assert_eq!(resolve_live_final(None, None), None);
    }

    #[test]
    fn live_final_streaming_wins_over_chunked() {
        // They never both run, but the ordering is fixed for determinism.
        let r = resolve_live_final(Some("stream".into()), Some("chunk".into()));
        assert_eq!(r.as_deref(), Some("stream"));
    }

    #[test]
    fn live_final_empty_streaming_yields_to_nonempty_chunked() {
        let r = resolve_live_final(Some(String::new()), Some("chunk".into()));
        assert_eq!(r.as_deref(), Some("chunk"));
    }

    // ── write_to_buf tests ──────────────────────────────────────────

    #[test]
    fn write_to_buf_normal_string() {
        let mut buf = vec![0u8; 64];
        let ptr = buf.as_mut_ptr() as *mut c_char;
        let result = write_to_buf("hello", ptr, 64);
        assert_eq!(result, 5, "should return number of bytes written");
        let written = unsafe { CStr::from_ptr(ptr).to_str().unwrap() };
        assert_eq!(written, "hello");
    }

    #[test]
    fn write_to_buf_null_pointer_returns_neg1() {
        let result = write_to_buf("hello", std::ptr::null_mut(), 64);
        assert_eq!(result, -1, "null buffer must return -1");
    }

    #[test]
    fn write_to_buf_zero_length_returns_neg1() {
        let mut buf = vec![0u8; 64];
        let ptr = buf.as_mut_ptr() as *mut c_char;
        let result = write_to_buf("hello", ptr, 0);
        assert_eq!(result, -1, "zero buf_len must return -1");
    }

    #[test]
    fn write_to_buf_negative_length_returns_neg1() {
        let mut buf = vec![0u8; 64];
        let ptr = buf.as_mut_ptr() as *mut c_char;
        let result = write_to_buf("hello", ptr, -5);
        assert_eq!(result, -1, "negative buf_len must return -1");
    }

    #[test]
    fn write_to_buf_truncates_long_string() {
        let mut buf = vec![0u8; 4]; // room for 3 chars + null
        let ptr = buf.as_mut_ptr() as *mut c_char;
        let result = write_to_buf("hello", ptr, 4);
        assert_eq!(result, 3, "should truncate to buf_len - 1");
        let written = unsafe { CStr::from_ptr(ptr).to_str().unwrap() };
        assert_eq!(written, "hel");
    }

    #[test]
    fn write_to_buf_empty_string() {
        let mut buf = vec![0xFFu8; 8];
        let ptr = buf.as_mut_ptr() as *mut c_char;
        let result = write_to_buf("", ptr, 8);
        assert_eq!(result, 0, "empty string writes 0 bytes");
        assert_eq!(buf[0], 0, "null terminator at position 0");
    }

    #[test]
    fn write_to_buf_exact_fit() {
        // "ab" needs 3 bytes (2 chars + null)
        let mut buf = vec![0u8; 3];
        let ptr = buf.as_mut_ptr() as *mut c_char;
        let result = write_to_buf("ab", ptr, 3);
        assert_eq!(result, 2);
        let written = unsafe { CStr::from_ptr(ptr).to_str().unwrap() };
        assert_eq!(written, "ab");
    }

    #[test]
    fn write_to_buf_one_byte_buffer_only_null() {
        let mut buf = vec![0xFFu8; 1];
        let ptr = buf.as_mut_ptr() as *mut c_char;
        let result = write_to_buf("hello", ptr, 1);
        assert_eq!(result, 0, "1-byte buffer can only hold null terminator");
        assert_eq!(buf[0], 0);
    }

    // ── legal notices + terms ───────────────────────────────────────

    #[test]
    fn legal_texts_report_their_length_and_fill_a_sized_buffer() {
        for (f, header) in [
            (
                dimmy_license_text as extern "C" fn(*mut c_char, c_int) -> c_int,
                "GNU AFFERO GENERAL PUBLIC LICENSE",
            ),
            (
                dimmy_third_party_notices as extern "C" fn(*mut c_char, c_int) -> c_int,
                "# Open source notices",
            ),
        ] {
            let needed = f(std::ptr::null_mut(), 0);
            assert!(needed > 1000, "embedded text suspiciously short: {needed}");
            let mut buf = vec![0u8; needed as usize + 1];
            let written = f(buf.as_mut_ptr() as *mut c_char, buf.len() as c_int);
            assert_eq!(written, needed);
            let text = unsafe { CStr::from_ptr(buf.as_ptr() as *const c_char) }
                .to_str()
                .expect("legal text is UTF-8");
            assert!(
                text.starts_with(header),
                "unexpected header: {:?}",
                &text[..40]
            );
        }
    }

    #[test]
    #[serial]
    fn terms_acceptance_is_only_ever_replaced_by_a_real_version() {
        ensure_test_state();
        let st = state();
        let get = || st.terms_accepted_version.lock().unwrap().clone();
        *st.terms_accepted_version.lock().unwrap() = String::new();

        apply_terms_accepted_version(st, "");
        assert_eq!(get(), "", "empty never applies");
        apply_terms_accepted_version(st, crate::TERMS_VERSION);
        assert_eq!(get(), crate::TERMS_VERSION);
        apply_terms_accepted_version(st, "");
        assert_eq!(get(), crate::TERMS_VERSION, "a blank save cannot un-accept");
        apply_terms_accepted_version(st, &"x".repeat(65));
        assert_eq!(get(), crate::TERMS_VERSION, "oversized value is ignored");

        *st.terms_accepted_version.lock().unwrap() = String::new();
    }

    // ── emit_event tests ────────────────────────────────────────────

    use std::sync::atomic::{AtomicBool, Ordering};

    static TEST_CB_CALLED: AtomicBool = AtomicBool::new(false);

    // Use UnsafeCell for test callback data to avoid static_mut_refs warning
    use std::cell::UnsafeCell;
    struct TestBuf(UnsafeCell<[u8; 512]>);
    unsafe impl Sync for TestBuf {}
    static TEST_CB_DATA: TestBuf = TestBuf(UnsafeCell::new([0; 512]));

    extern "C" fn test_callback(ptr: *const c_char) {
        TEST_CB_CALLED.store(true, Ordering::SeqCst);
        if !ptr.is_null() {
            let s = unsafe { CStr::from_ptr(ptr) };
            let bytes = s.to_bytes();
            unsafe {
                let buf = &mut *TEST_CB_DATA.0.get();
                let len = bytes.len().min(511);
                buf[..len].copy_from_slice(&bytes[..len]);
                buf[len] = 0;
            }
        }
    }

    #[test]
    #[serial]
    fn emit_event_with_no_callback_does_not_panic() {
        // Reset callback to None
        if let Ok(mut guard) = EVENT_CALLBACK.lock() {
            *guard = None;
        }
        // Should not panic
        emit_event("test", "{}");
    }

    /// Every `format!`-built event payload goes through
    /// `json_escape_str`. Pin the full escape table: a transcript
    /// with a newline or a Windows path used to produce INVALID JSON
    /// and the host silently dropped the event.
    #[test]
    fn json_escape_str_produces_parseable_json_for_hostile_strings() {
        for hostile in [
            r#"quote " inside"#,
            r"back\slash and C:\Users\x",
            "multi\nline\r\ntext",
            "tab\there",
            "control\u{1}char",
            "unicode è ok 日本語 🎤",
            "",
        ] {
            let payload = format!(r#"{{"v":"{}"}}"#, json_escape_str(hostile));
            let v: serde_json::Value = serde_json::from_str(&payload)
                .unwrap_or_else(|e| panic!("invalid JSON for {:?}: {} ({})", hostile, payload, e));
            assert_eq!(v["v"], *hostile, "roundtrip must preserve the string");
        }
    }

    /// Host-contract pins for the shared payload builders. The hosts
    /// parse exactly these keys ({"message"}, {"text"}).
    #[test]
    fn message_and_transcript_payload_builders_roundtrip() {
        let m = message_error_payload("Local LLM: model load failed at C:\\models\\x.gguf");
        let v: serde_json::Value = serde_json::from_str(&m).expect("message payload valid JSON");
        assert!(v["message"]
            .as_str()
            .unwrap()
            .contains("C:\\models\\x.gguf"));

        let t = transcript_ready_payload("line one\nline \"two\"");
        let v: serde_json::Value = serde_json::from_str(&t).expect("text payload valid JSON");
        assert_eq!(v["text"], "line one\nline \"two\"");
    }

    /// The structured STT-failure payload is a HOST CONTRACT: Win and
    /// Mac key their failure toast off `source` and pick the hint from
    /// `category`. Pin the shape + JSON escaping (provider error
    /// strings can contain quotes and backslashes).
    #[test]
    fn stt_error_event_payload_shape_and_escaping() {
        let p = stt_error_event_payload("HTTP 403", "groq", "auth");
        let v: serde_json::Value = serde_json::from_str(&p).expect("payload must be valid JSON");
        assert_eq!(v["message"], "HTTP 403");
        assert_eq!(v["source"], "stt");
        assert_eq!(v["provider"], "groq");
        assert_eq!(v["category"], "auth");

        let tricky = stt_error_event_payload(r#"path "C:\x" bad"#, "openai", "network");
        let v: serde_json::Value =
            serde_json::from_str(&tricky).expect("escaped payload must be valid JSON");
        assert_eq!(v["message"], r#"path "C:\x" bad"#);
    }

    /// An LLM failure used to emit `{"message":"LLM: HTTP 413"}` -- no
    /// `source`, so every host flashed the pill and showed no toast. The
    /// lesson from four unexplained Groq 403s was applied to the STT leg
    /// in July and not to this one, and twelve Groq 413s in August went
    /// exactly as unexplained.
    #[test]
    fn llm_error_payload_carries_the_source_that_earns_a_toast() {
        let p = error_event_payload("llm", "HTTP 413", "groq", "too_large");
        let v: serde_json::Value = serde_json::from_str(&p).expect("payload must be valid JSON");
        assert_eq!(v["source"], "llm");
        assert_eq!(v["provider"], "groq");
        assert_eq!(v["category"], "too_large");
        assert_eq!(v["message"], "HTTP 413");
    }

    /// `error_category(msg, None)` filed every HTTP failure of the LLM
    /// leg under "unknown", because the status was thrown away before the
    /// call. 413 gets its own category so the hint can name both causes
    /// without anyone reading the response body.
    #[test]
    fn a_cli_exit_code_is_not_reported_as_an_http_status() {
        let exit = crate::error::LlmError::Api {
            status: 1,
            body: String::new(),
        };
        assert_eq!(llm_report_kind(&exit, "client_error"), "cli_exit");
        let http = crate::error::LlmError::Api {
            status: 400,
            body: String::new(),
        };
        assert_eq!(llm_report_kind(&http, "client_error"), "client_error");
    }

    #[test]
    fn llm_http_status_reaches_the_category() {
        let too_large = crate::error::LlmError::Api {
            status: 413,
            body: String::new(),
        };
        assert_eq!(llm_http_status(&too_large), Some(413));
        assert_eq!(
            crate::telemetry::sanitize::error_category("HTTP 413", llm_http_status(&too_large)),
            "too_large"
        );

        let offline = crate::error::LlmError::Network("dns failure".into());
        assert_eq!(llm_http_status(&offline), None);
    }

    #[test]
    #[serial]
    fn emit_event_calls_registered_callback() {
        TEST_CB_CALLED.store(false, Ordering::SeqCst);
        unsafe {
            *TEST_CB_DATA.0.get() = [0; 512];
        }

        if let Ok(mut guard) = EVENT_CALLBACK.lock() {
            *guard = Some(test_callback);
        }

        emit_event("recording_started", r#"{"foo":"bar"}"#);

        assert!(
            TEST_CB_CALLED.load(Ordering::SeqCst),
            "callback must be called"
        );
        let received = unsafe { CStr::from_ptr((*TEST_CB_DATA.0.get()).as_ptr() as *const c_char) };
        let json_str = received.to_str().unwrap();
        assert!(json_str.contains(r#""event":"recording_started""#));
        assert!(json_str.contains(r#""payload":{"foo":"bar"}"#));

        // Cleanup
        if let Ok(mut guard) = EVENT_CALLBACK.lock() {
            *guard = None;
        }
    }

    #[test]
    fn legal_documents_are_json_blocks_with_the_length_contract() {
        for kind in [0, 1] {
            let len = dimmy_legal_document(kind, std::ptr::null_mut(), 0);
            assert!(len > 1000, "kind {kind}: {len}");
            let mut buf = vec![0u8; len as usize + 1];
            dimmy_legal_document(kind, buf.as_mut_ptr() as *mut c_char, buf.len() as c_int);
            let text = std::str::from_utf8(&buf[..len as usize]).unwrap();
            let v: serde_json::Value = serde_json::from_str(text).unwrap();
            assert_eq!(v[0]["t"], "heading", "kind {kind} opens with its title");
        }
        assert_eq!(dimmy_legal_document(7, std::ptr::null_mut(), 0), -1);
    }

    // ── dictation session FFI ────────────────────────────────────

    #[test]
    #[serial]
    fn dictation_session_ffi_codes_round_trip() {
        dimmy_dictation_input(6, 0, 0); // cancel: start from idle
        assert_eq!(dimmy_dictation_phase(), 0);
        assert_eq!(dimmy_dictation_input(1, 0, 0), 1, "toggle press starts");
        assert_eq!(dimmy_dictation_phase(), 1);
        assert_eq!(dimmy_dictation_input(3, 0, 0), 2, "stop finishes");
        assert_eq!(dimmy_dictation_phase(), 2);
        assert_eq!(
            dimmy_dictation_input(1, 1, 1),
            4,
            "press while finishing: busy"
        );
        assert_eq!(dimmy_dictation_input(5, 0, 0), 0, "delivered");
        assert_eq!(dimmy_dictation_phase(), 0);
        assert_eq!(dimmy_dictation_input(1, 0, 1), 1, "hold press starts");
        assert_eq!(
            dimmy_dictation_input(2, 0, 0),
            3,
            "an instant release discards"
        );
        assert_eq!(dimmy_dictation_input(9, 0, 0), -1);
        assert_eq!(dimmy_dictation_input(1, 7, 0), -1);
        assert_eq!(dimmy_dictation_input(1, 0, 7), -1);
        assert_eq!(dimmy_dictation_phase(), 0);
    }

    // ── hotkey edges ─────────────────────────────────────────────

    static HOTKEY_EVENTS: Mutex<Vec<String>> = Mutex::new(Vec::new());

    extern "C" fn hotkey_callback(ptr: *const c_char) {
        let json = unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned();
        if json.contains(r#""event":"hotkey""#) {
            HOTKEY_EVENTS.lock().unwrap().push(json);
        }
    }

    fn wait_for_hotkey_events(n: usize) -> Vec<serde_json::Value> {
        for _ in 0..200 {
            let got = HOTKEY_EVENTS.lock().unwrap().clone();
            if got.len() >= n {
                return got
                    .iter()
                    .map(|j| {
                        serde_json::from_str::<serde_json::Value>(j).unwrap()["payload"].clone()
                    })
                    .collect();
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("expected {n} hotkey events");
    }

    /// The host used to read each binding's edges from a one-slot mailbox
    /// every 10 ms: a press and its release inside one poll left only
    /// "released", and in toggle mode that press was lost. Every edge is an
    /// event now, delivered in order.
    #[test]
    #[serial]
    fn every_hotkey_edge_arrives_in_order_even_back_to_back() {
        use crate::hotkey::{deliver_edge, start_edge_dispatcher, Which};
        HOTKEY_EVENTS.lock().unwrap().clear();
        if let Ok(mut guard) = EVENT_CALLBACK.lock() {
            *guard = Some(hotkey_callback);
        }
        start_edge_dispatcher();

        deliver_edge(Which::Dictation, crate::hotkey::Transition::Pressed);
        deliver_edge(Which::Dictation, crate::hotkey::Transition::Released);
        deliver_edge(Which::Meeting, crate::hotkey::Transition::Pressed);
        deliver_edge(Which::Command, crate::hotkey::Transition::None);
        deliver_edge(Which::Command, crate::hotkey::Transition::Released);

        let events = wait_for_hotkey_events(4);
        std::thread::sleep(std::time::Duration::from_millis(50));
        let all = HOTKEY_EVENTS.lock().unwrap().len();
        if let Ok(mut guard) = EVENT_CALLBACK.lock() {
            *guard = None;
        }

        let pairs: Vec<(String, String)> = events
            .iter()
            .map(|p| {
                (
                    p["binding"].as_str().unwrap().to_string(),
                    p["edge"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        assert_eq!(
            pairs,
            [
                ("dictation".to_string(), "pressed".to_string()),
                ("dictation".to_string(), "released".to_string()),
                ("meeting".to_string(), "pressed".to_string()),
                ("command".to_string(), "released".to_string()),
            ]
        );
        assert_eq!(all, 4, "Transition::None is not an edge");
    }

    // ── shortcut recorder ────────────────────────────────────────

    static RECORDER_EVENTS: Mutex<Vec<String>> = Mutex::new(Vec::new());

    extern "C" fn recorder_callback(ptr: *const c_char) {
        let json = unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned();
        if json.contains(r#""event":"hotkey_recorder""#) {
            RECORDER_EVENTS.lock().unwrap().push(json);
        }
    }

    fn wait_for_recorder_events(n: usize) -> Vec<serde_json::Value> {
        for _ in 0..200 {
            let got = RECORDER_EVENTS.lock().unwrap().clone();
            if got.len() >= n {
                return got
                    .iter()
                    .map(|j| {
                        serde_json::from_str::<serde_json::Value>(j).unwrap()["payload"].clone()
                    })
                    .collect();
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("expected {n} hotkey_recorder events");
    }

    // Native key codes as each host feeds them: Windows VKs, macOS keycodes.
    #[cfg(target_os = "macos")]
    const REC_KEYS: (u32, u32, u32, u32) = (0x35, 0x3B, 0x38, 0x02);
    #[cfg(not(target_os = "macos"))]
    const REC_KEYS: (u32, u32, u32, u32) = (0x1B, 0xA2, 0xA0, 0x44);
    #[cfg(target_os = "macos")]
    const REC_LABELS: (&str, &str) = ("⌃", "⇧");
    #[cfg(not(target_os = "macos"))]
    const REC_LABELS: (&str, &str) = ("Ctrl", "Shift");

    #[test]
    #[serial]
    fn recorder_session_publishes_each_key_down_with_its_verdict() {
        let (esc, ctrl, shift, d) = REC_KEYS;
        let (l_ctrl, l_shift) = REC_LABELS;
        RECORDER_EVENTS.lock().unwrap().clear();
        if let Ok(mut guard) = EVENT_CALLBACK.lock() {
            *guard = Some(recorder_callback);
        }
        let target = CString::new("command").unwrap();
        let current =
            CString::new(r#"{"dictation":"win+alt","dictionary":"ctrl+shift+d"}"#).unwrap();

        assert_eq!(
            dimmy_hotkey_recorder_key(ctrl, 1),
            0,
            "no session: keys pass"
        );
        assert_eq!(
            unsafe { dimmy_hotkey_recorder_start(target.as_ptr(), current.as_ptr()) },
            0
        );
        assert_eq!(dimmy_hotkey_recorder_is_active(), 1);
        assert_eq!(
            dimmy_hotkey_recorder_key(esc, 1),
            0,
            "Esc alone is for the dialog"
        );
        assert_eq!(dimmy_hotkey_recorder_key(ctrl, 1), 1, "Ctrl is recorded");
        assert_eq!(dimmy_hotkey_recorder_key(shift, 1), 1, "Shift is recorded");
        assert_eq!(dimmy_hotkey_recorder_key(d, 1), 1, "D is recorded");

        let events = wait_for_recorder_events(3);
        dimmy_hotkey_recorder_stop();
        if let Ok(mut guard) = EVENT_CALLBACK.lock() {
            *guard = None;
        }

        assert_eq!(events[0]["keys"], serde_json::json!([l_ctrl]));
        assert_eq!(events[0]["can_save"], false);
        assert_eq!(events[1]["keys"], serde_json::json!([l_ctrl, l_shift]));
        let last = &events[2];
        assert_eq!(last["target"], "command");
        assert_eq!(last["keys"], serde_json::json!([l_ctrl, l_shift, "D"]));
        assert_eq!(last["combo"], "ctrl+shift+d");
        assert_eq!(last["can_save"], false);
        assert_eq!(
            last["error"],
            "Already used by the add-to-dictionary shortcut."
        );
        assert_eq!(last["key"], "d");
        assert_eq!(last["mods"]["shift"], true);
        assert_eq!(dimmy_hotkey_recorder_is_active(), 0);
        assert_eq!(
            dimmy_hotkey_recorder_key(ctrl, 1),
            0,
            "closed: keys pass again"
        );
    }

    #[test]
    #[serial]
    fn recorder_start_rejects_bad_arguments() {
        dimmy_hotkey_recorder_stop();
        let bad_target = CString::new("pill").unwrap();
        let ok_target = CString::new("meeting").unwrap();
        let current = CString::new("{}").unwrap();
        let garbage = CString::new("not json").unwrap();
        unsafe {
            assert_eq!(
                dimmy_hotkey_recorder_start(std::ptr::null(), current.as_ptr()),
                -1
            );
            assert_eq!(
                dimmy_hotkey_recorder_start(bad_target.as_ptr(), current.as_ptr()),
                -1
            );
            assert_eq!(
                dimmy_hotkey_recorder_start(ok_target.as_ptr(), garbage.as_ptr()),
                -2
            );
        }
        assert!(!crate::hotkey_recorder::is_active());
    }

    // ── Test helper: minimal AppState for unit tests ────────────────

    use std::sync::Once;

    static INIT_TEST_STATE: Once = Once::new();

    /// Initialize GLOBAL_STATE with a minimal AppState for testing.
    /// Safe to call multiple times — OnceLock + Once ensure single init.
    pub(crate) fn ensure_test_state() {
        INIT_TEST_STATE.call_once(|| {
            // Isolate every config-derived path (config.json, keys.enc, …)
            // into a per-process temp dir. Without this, tests that call
            // dimmy_set_config_json would save the synthetic test state
            // over the developer's REAL config (burned 2026-07-02).
            let dir = std::env::temp_dir().join(format!("dimmy-test-{}", std::process::id()));
            let _ = std::fs::create_dir_all(&dir);
            std::env::set_var("DIMMY_TEST_CONFIG_DIR", &dir);
            let (tx, _rx) = std::sync::mpsc::channel();
            let test_state = AppState {
                recording: Mutex::new(false),
                api_key: Mutex::new(Some("test-key-123".to_string())),
                api_url: Mutex::new(
                    "https://api.groq.com/openai/v1/audio/transcriptions".to_string(),
                ),
                api_model: Mutex::new("whisper-large-v3-turbo".to_string()),
                language: Mutex::new("en".to_string()),
                prompt: Mutex::new(String::new()),
                user_dict: Mutex::new(Vec::new()),
                shortcut_mode: Mutex::new("toggle".to_string()),
                shortcut: Mutex::new("ctrl+shift".to_string()),
                selected_device: Mutex::new(None),
                audio_sample_rate: Mutex::new(16000),
                transcript: Mutex::new(String::new()),
                audio_buffer: Arc::new(Mutex::new(Vec::new())),
                audio_tx: Mutex::new(tx),
                streaming_active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                llm_enabled: Mutex::new(false),
                llm_style: Mutex::new(crate::llm::LlmStyle::Off),
                llm_tone: Mutex::new(crate::llm::LlmTone::None),
                llm_custom_prompt: Mutex::new(String::new()),
                llm_translate_to: Mutex::new(String::new()),
                llm_api_url: Mutex::new(String::new()),
                llm_api_model: Mutex::new(String::new()),
                llm_use_same_key: Mutex::new(true),
                llm_auth_method: Mutex::new("api_key".to_string()),
                recap_auth_method: Mutex::new(String::new()),
                recap_use_same_key: Mutex::new(true),
                llm_api_key: Mutex::new(None),
                llm_log_enabled: Mutex::new(false),
                recap_model_override: Mutex::new(String::new()),
                chunk_streaming_enabled: Mutex::new(false),
                streaming_dictation: Mutex::new(false),
                gemini_cli_enabled: Mutex::new(false),
                telegram_enabled: Mutex::new(false),
                telegram_auto_process: Mutex::new(false),
                preprocessing_enabled: Mutex::new(true),
                audio_debug_enabled: Mutex::new(false),
                ggml_debug_logging: Mutex::new(false),
                use_keyring: Mutex::new(false),
                stt_mode: Mutex::new("local".to_string()),
                local_model: Mutex::new("ggml-base-q8_0.bin".to_string()),
                local_stt_backend: Mutex::new("whisper".to_string()),
                qwen_asr_model: Mutex::new(crate::qwen_asr::DEFAULT_MODEL.to_string()),
                nemotron_model: Mutex::new(crate::nemotron::MODEL_CHOICE_Q8.to_string()),
                live_captions_enabled: Mutex::new(true),
                call_detect_enabled: Mutex::new(true),
                call_detect_auto_record: Mutex::new(false),
                call_detect_excluded_apps: Mutex::new(vec!["discord".to_string()]),
                call_detect_cooldown_secs: Mutex::new(1800),
                call_detect_min_active_secs: Mutex::new(5),
                call_detect_timeout_cooldown_secs: Mutex::new(300),
                save_audio_in_history: Mutex::new(false),
                history_audio_keep_days: Mutex::new(30),
                history_audio_max_mb: Mutex::new(5_000),
                auto_recap_threshold_secs: Mutex::new(60),
                meeting_generate_recap: Mutex::new(true),
                diarization_enabled: Mutex::new(false),
                filler_removal_enabled: Mutex::new(true),
                llm_mode: Mutex::new("cloud".to_string()),
                local_llm_model: Mutex::new(crate::local_llm::DEFAULT_LLM_MODEL.to_string()),
                border_style: Mutex::new("Rainbow".to_string()),
                waveform_style: Mutex::new("Bars".to_string()),
                overlay_position: Mutex::new("Bottom Right".to_string()),
                keep_in_clipboard: Mutex::new(false),
                input_gain: Arc::new(std::sync::atomic::AtomicU32::new(1.0f32.to_bits())),
                loopback_gain: Arc::new(std::sync::atomic::AtomicU32::new(1.0f32.to_bits())),
                audio_source: Mutex::new("mic".to_string()),
                meeting_chunk_secs: Mutex::new(15.0f32),
                meeting_storage_path: Mutex::new(String::new()),
                terms_accepted_version: Mutex::new(String::new()),
                analytics_consent: Mutex::new(None),
                crash_reports_consent: Mutex::new(None),
                notion_target_id: Mutex::new(String::new()),
                confluence_site: Mutex::new(String::new()),
                confluence_email: Mutex::new(String::new()),
                confluence_space_id: Mutex::new(String::new()),
                confluence_space_key: Mutex::new(String::new()),
                confluence_space_name: Mutex::new(String::new()),
                confluence_parent_id: Mutex::new(String::new()),
                confluence_auto_send: Mutex::new(false),
                notion_target_kind: Mutex::new(String::new()),
                notion_target_title: Mutex::new(String::new()),
                notion_auto_send: Mutex::new(false),
                calendar_context_enabled: Mutex::new(false),
                audio_buffer_secondary: Arc::new(Mutex::new(Vec::new())),
                key_store: crate::keystore::KeyStore::new(),
                audio_debug_session_dir: Mutex::new(None),
                window_anchor: Mutex::new(None),
                stats_total_words: Mutex::new(100),
                stats_total_speaking_secs: Mutex::new(60.0),
                app_rules: Mutex::new(Vec::new()),
                current_app_context: Mutex::new(crate::app_rules::AppContext::default()),
                history_store: Mutex::new(
                    crate::history::HistoryStore::new(std::path::Path::new(":memory:")).ok(),
                ),
            };
            let _ = GLOBAL_STATE.set(test_state);
        });
    }

    // ── dimmy_has_api_key tests ─────────────────────────────────────

    #[test]
    #[serial]
    fn has_api_key_returns_1_when_key_set() {
        ensure_test_state();
        let result = dimmy_has_api_key();
        assert_eq!(result, 1, "test state has api key");
    }

    // ── dimmy_is_recording tests ────────────────────────────────────

    #[test]
    #[serial]
    fn is_recording_returns_0_when_not_recording() {
        ensure_test_state();
        // Ensure not recording
        if let Ok(mut r) = state().recording.lock() {
            *r = false;
        }
        assert_eq!(dimmy_is_recording(), 0);
    }

    #[test]
    #[serial]
    fn is_recording_returns_1_when_recording() {
        ensure_test_state();
        if let Ok(mut r) = state().recording.lock() {
            *r = true;
        }
        let result = dimmy_is_recording();
        // Reset
        if let Ok(mut r) = state().recording.lock() {
            *r = false;
        }
        assert_eq!(result, 1);
    }

    // ── dimmy_get_amplitude tests ───────────────────────────────────

    #[test]
    #[serial]
    fn get_amplitude_returns_zero_for_empty_buffer() {
        ensure_test_state();
        if let Ok(mut b) = state().audio_buffer.lock() {
            b.clear();
        }
        let amp = dimmy_get_amplitude();
        assert_eq!(amp, 0.0);
    }

    #[test]
    #[serial]
    fn get_amplitude_covers_50_ms_at_the_capture_rate() {
        ensure_test_state();
        let saved_rate = *state().audio_sample_rate.lock().unwrap();
        *state().audio_sample_rate.lock().unwrap() = 48_000;
        let mut samples = vec![0.0f32; 3000];
        samples[3000 - 2000] = 0.9; // 42 ms back: inside 50 ms at 48 kHz.
        samples[0] = 1.0; // 62 ms back: outside.
        if let Ok(mut b) = state().audio_buffer.lock() {
            b.clear();
            b.extend_from_slice(&samples);
        }
        let amp = dimmy_get_amplitude();
        *state().audio_sample_rate.lock().unwrap() = saved_rate;
        assert!((amp - 0.9).abs() < 0.001, "peak should be 0.9, got {}", amp);
    }

    #[test]
    #[serial]
    fn get_amplitude_returns_peak_value() {
        ensure_test_state();
        if let Ok(mut b) = state().audio_buffer.lock() {
            b.clear();
            // Put some samples in
            b.extend_from_slice(&[0.1, -0.5, 0.3, 0.7, -0.2]);
        }
        let amp = dimmy_get_amplitude();
        assert!((amp - 0.7).abs() < 0.001, "peak should be 0.7, got {}", amp);
    }

    #[test]
    #[serial]
    fn get_amplitude_clamps_to_1() {
        ensure_test_state();
        if let Ok(mut b) = state().audio_buffer.lock() {
            b.clear();
            b.extend_from_slice(&[0.5, 2.0, 0.3]); // 2.0 exceeds range
        }
        let amp = dimmy_get_amplitude();
        assert!(amp <= 1.0, "amplitude must be clamped to 1.0, got {}", amp);
    }

    // ── dimmy_start_recording tests ─────────────────────────────────

    #[test]
    #[serial]
    fn start_recording_returns_neg2_if_already_recording() {
        ensure_test_state();
        if let Ok(mut r) = state().recording.lock() {
            *r = true;
        }
        let result = dimmy_start_recording();
        // Reset
        if let Ok(mut r) = state().recording.lock() {
            *r = false;
        }
        assert_eq!(result, -2, "already recording should return -2");
    }

    #[test]
    #[serial]
    fn start_recording_returns_neg1_if_no_key_cloud_mode() {
        ensure_test_state();
        // Set cloud mode — API key is required
        let old_mode = state().stt_mode.lock().unwrap().clone();
        *state().stt_mode.lock().unwrap() = "cloud".to_string();
        // Temporarily remove key
        let old_key = state().api_key.lock().unwrap().take();
        if let Ok(mut r) = state().recording.lock() {
            *r = false;
        }
        let result = dimmy_start_recording();
        // Restore key and mode
        *state().api_key.lock().unwrap() = old_key;
        *state().stt_mode.lock().unwrap() = old_mode;
        assert_eq!(result, -1, "no API key in cloud mode should return -1");
    }

    // ── dimmy_cancel_recording tests ────────────────────────────────

    #[test]
    #[serial]
    fn cancel_recording_clears_buffer_and_stops() {
        ensure_test_state();
        // Set up as if recording
        if let Ok(mut r) = state().recording.lock() {
            *r = true;
        }
        if let Ok(mut b) = state().audio_buffer.lock() {
            b.extend_from_slice(&[0.1, 0.2, 0.3]);
        }

        dimmy_cancel_recording();

        let is_rec = state().recording.lock().map(|r| *r).unwrap_or(true);
        let buf_len = state().audio_buffer.lock().map(|b| b.len()).unwrap_or(999);
        assert!(!is_rec, "recording must be false after cancel");
        assert_eq!(buf_len, 0, "buffer must be cleared after cancel");
    }

    #[test]
    #[serial]
    fn the_session_follows_the_cores_own_cancel() {
        ensure_test_state();
        dimmy_dictation_input(6, 0, 0);
        assert_eq!(dimmy_dictation_input(1, 0, 0), 1, "toggle press starts");
        assert_eq!(dimmy_dictation_phase(), 1);
        // The host never says Cancel: the core's cancel is enough.
        dimmy_cancel_recording();
        assert_eq!(dimmy_dictation_phase(), 0);
    }

    // ── dimmy_cycle_llm_style tests ─────────────────────────────────

    #[test]
    #[serial]
    fn cycle_llm_style_forward_wraps_around() {
        ensure_test_state();
        // Set to last style
        let styles = crate::llm::LlmStyle::ALL;
        if let Ok(mut s) = state().llm_style.lock() {
            *s = styles[styles.len() - 1];
        }
        dimmy_cycle_llm_style(1);
        let current = *state().llm_style.lock().unwrap();
        assert_eq!(current, styles[0], "should wrap to first style");
    }

    #[test]
    #[serial]
    fn cycle_llm_style_backward_wraps_around() {
        ensure_test_state();
        let styles = crate::llm::LlmStyle::ALL;
        if let Ok(mut s) = state().llm_style.lock() {
            *s = styles[0];
        }
        dimmy_cycle_llm_style(-1);
        let current = *state().llm_style.lock().unwrap();
        assert_eq!(
            current,
            styles[styles.len() - 1],
            "should wrap to last style"
        );
    }

    // ── dimmy_cycle_llm_tone tests ──────────────────────────────────

    #[test]
    #[serial]
    fn cycle_llm_tone_forward_wraps_around() {
        ensure_test_state();
        let tones = crate::llm::LlmTone::ALL;
        if let Ok(mut t) = state().llm_tone.lock() {
            *t = tones[tones.len() - 1];
        }
        dimmy_cycle_llm_tone(1);
        let current = *state().llm_tone.lock().unwrap();
        assert_eq!(current, tones[0], "should wrap to first tone");
    }

    // ── dimmy_update_stats tests ────────────────────────────────────

    #[test]
    #[serial]
    fn update_stats_accumulates() {
        ensure_test_state();
        let words_before = *state().stats_total_words.lock().unwrap();
        let secs_before = *state().stats_total_speaking_secs.lock().unwrap();

        dimmy_update_stats(42, 10.5);

        let words_after = *state().stats_total_words.lock().unwrap();
        let secs_after = *state().stats_total_speaking_secs.lock().unwrap();

        assert_eq!(words_after, words_before + 42);
        assert!((secs_after - (secs_before + 10.5)).abs() < 0.001);
    }

    // ── dimmy_get_config_json tests ─────────────────────────────────

    #[test]
    #[serial]
    fn get_config_json_returns_valid_json() {
        ensure_test_state();
        let mut buf = vec![0u8; 8192];
        let ptr = buf.as_mut_ptr() as *mut c_char;
        let len = dimmy_get_config_json(ptr, 8192);
        assert!(len > 0, "should return positive length");

        let json_str = unsafe { CStr::from_ptr(ptr).to_str().unwrap() };
        let parsed: serde_json::Value =
            serde_json::from_str(json_str).expect("config JSON must be valid");
        assert!(parsed["has_key"].as_bool().unwrap(), "test state has key");
        assert_eq!(parsed["language"].as_str().unwrap(), "en");
    }

    #[test]
    #[serial]
    fn get_config_json_null_buf_returns_neg1() {
        ensure_test_state();
        let result = dimmy_get_config_json(std::ptr::null_mut(), 100);
        assert_eq!(result, -1);
    }

    fn read_config_json() -> serde_json::Value {
        let mut buf = vec![0u8; 1 << 16];
        let len = dimmy_get_config_json(buf.as_mut_ptr() as *mut c_char, buf.len() as c_int);
        assert!(
            len > 0 && (len as usize) < buf.len() - 4,
            "config json must fit"
        );
        serde_json::from_slice(&buf[..len as usize]).expect("config json must parse")
    }

    /// The hosts read the config only through the getter, so it must carry
    /// every field `save_config_file` persists, with the same value.
    #[test]
    #[serial]
    fn config_getter_has_every_persisted_field() {
        ensure_test_state();
        let persisted = crate::config_to_json(&crate::snapshot_config(state()).unwrap());
        let got = read_config_json();
        for (key, value) in persisted.as_object().unwrap() {
            assert_eq!(
                got.get(key),
                Some(value),
                "getter must return persisted key {key}"
            );
        }
    }

    /// Key names and JSON types the hosts already depend on.
    const GETTER_KEY_TYPES: &[(&str, &str)] = &[
        ("analytics_consent", "null"),
        ("api_model", "string"),
        ("api_url", "string"),
        ("app_rules", "array"),
        ("audio_debug_enabled", "bool"),
        ("audio_source", "string"),
        ("auto_recap_threshold_secs", "number"),
        ("border_style", "string"),
        ("calendar_context_enabled", "bool"),
        ("call_detect_auto_record", "bool"),
        ("call_detect_cooldown_secs", "number"),
        ("call_detect_enabled", "bool"),
        ("call_detect_excluded_apps", "array"),
        ("call_detect_min_active_secs", "number"),
        ("call_detect_timeout_cooldown_secs", "number"),
        ("chunk_streaming_enabled", "bool"),
        ("confluence_auto_send", "bool"),
        ("confluence_email", "string"),
        ("confluence_parent_id", "string"),
        ("confluence_site", "string"),
        ("confluence_space_id", "string"),
        ("confluence_space_key", "string"),
        ("confluence_space_name", "string"),
        ("crash_reports_consent", "null"),
        ("devices", "array"),
        ("diarization_enabled", "bool"),
        ("filler_removal_enabled", "bool"),
        ("gemini_cli_enabled", "bool"),
        ("ggml_debug_logging", "bool"),
        ("has_anthropic_llm_key", "bool"),
        ("has_anthropic_recap_key", "bool"),
        ("has_custom_key", "bool"),
        ("has_custom_llm_key", "bool"),
        ("has_custom_recap_key", "bool"),
        ("has_deepgram_key", "bool"),
        ("has_fireworks_key", "bool"),
        ("has_fireworks_llm_key", "bool"),
        ("has_fireworks_recap_key", "bool"),
        ("has_gemini_key", "bool"),
        ("has_gemini_llm_key", "bool"),
        ("has_gemini_recap_key", "bool"),
        ("has_groq_key", "bool"),
        ("has_groq_llm_key", "bool"),
        ("has_groq_recap_key", "bool"),
        ("has_key", "bool"),
        ("has_llm_anthropic_key", "bool"),
        ("has_llm_custom_key", "bool"),
        ("has_llm_gemini_key", "bool"),
        ("has_llm_groq_key", "bool"),
        ("has_llm_key", "bool"),
        ("has_llm_openai_key", "bool"),
        ("has_llm_openrouter_key", "bool"),
        ("has_notion_token", "bool"),
        ("has_openai_key", "bool"),
        ("has_openai_llm_key", "bool"),
        ("has_openai_recap_key", "bool"),
        ("has_openrouter_key", "bool"),
        ("has_openrouter_llm_key", "bool"),
        ("has_openrouter_recap_key", "bool"),
        ("has_together_key", "bool"),
        ("has_together_llm_key", "bool"),
        ("has_together_recap_key", "bool"),
        ("history_audio_keep_days", "number"),
        ("history_audio_max_mb", "number"),
        ("input_gain", "number"),
        ("keep_in_clipboard", "bool"),
        ("language", "string"),
        ("live_captions_enabled", "bool"),
        ("llm_api_model", "string"),
        ("llm_api_url", "string"),
        ("llm_auth_method", "string"),
        ("llm_custom_prompt", "string"),
        ("llm_enabled", "bool"),
        ("llm_log_enabled", "bool"),
        ("llm_mode", "string"),
        ("llm_style", "string"),
        ("llm_tone", "string"),
        ("llm_translate_to", "string"),
        ("llm_use_same_key", "bool"),
        ("local_llm_model", "string"),
        ("local_model", "string"),
        ("local_stt_backend", "string"),
        ("meeting_generate_recap", "bool"),
        ("meeting_storage_path", "string"),
        ("nemotron_model", "string"),
        ("notion_auto_send", "bool"),
        ("notion_target_id", "string"),
        ("notion_target_kind", "string"),
        ("notion_target_title", "string"),
        ("overlay_position", "string"),
        ("preprocessing_enabled", "bool"),
        ("prompt", "string"),
        ("qwen_asr_model", "string"),
        ("recap_auth_method", "string"),
        ("recap_model_override", "string"),
        ("recap_use_same_key", "bool"),
        ("save_audio_in_history", "bool"),
        ("selected_device", "null"),
        ("shortcut", "string"),
        ("shortcut_mode", "string"),
        ("stats_total_speaking_secs", "number"),
        ("stats_total_words", "number"),
        ("streaming_dictation", "bool"),
        ("stt_mode", "string"),
        ("telegram_auto_process", "bool"),
        ("telegram_enabled", "bool"),
        ("terms_accepted_version", "string"),
        ("use_keyring", "bool"),
        ("user_dict", "array"),
        ("waveform_style", "string"),
    ];

    #[test]
    #[serial]
    fn config_getter_keeps_its_key_names_and_types() {
        ensure_test_state();
        let got = read_config_json();
        for (key, kind) in GETTER_KEY_TYPES {
            let actual = match got.get(*key) {
                None => "missing",
                Some(serde_json::Value::Null) => "null",
                Some(serde_json::Value::Bool(_)) => "bool",
                Some(serde_json::Value::Number(_)) => "number",
                Some(serde_json::Value::String(_)) => "string",
                Some(serde_json::Value::Array(_)) => "array",
                Some(serde_json::Value::Object(_)) => "object",
            };
            assert_eq!(actual, *kind, "key {key}");
        }
    }

    #[test]
    fn write_to_buf_never_cuts_a_utf8_character() {
        // 'è' is two bytes, so a 3-byte buffer (2 + NUL) holds only "a".
        let mut buf = [0x7fu8; 3];
        let n = write_to_buf("a\u{e8}", buf.as_mut_ptr() as *mut c_char, 3);
        assert_eq!(n, 1);
        assert_eq!(&buf[..2], b"a\0");
        let mut whole = [0u8; 4];
        assert_eq!(
            write_to_buf("a\u{e8}", whole.as_mut_ptr() as *mut c_char, 4),
            3
        );
        assert_eq!(std::str::from_utf8(&whole[..3]).unwrap(), "a\u{e8}");
    }

    // ── dimmy_set_config_json tests ─────────────────────────────────

    #[test]
    #[serial]
    fn set_config_json_empty_device_means_system_default() {
        ensure_test_state();
        let pin = CString::new(r#"{"selected_device":"Test Mic"}"#).unwrap();
        assert_eq!(unsafe { dimmy_set_config_json(pin.as_ptr()) }, 0);
        assert_eq!(
            state().selected_device.lock().unwrap().as_deref(),
            Some("Test Mic")
        );

        // A save that does not mention the device leaves the choice alone.
        let omitted = CString::new(r#"{"language":"en"}"#).unwrap();
        assert_eq!(unsafe { dimmy_set_config_json(omitted.as_ptr()) }, 0);
        assert_eq!(
            state().selected_device.lock().unwrap().as_deref(),
            Some("Test Mic")
        );

        let clear = CString::new(r#"{"selected_device":""}"#).unwrap();
        assert_eq!(unsafe { dimmy_set_config_json(clear.as_ptr()) }, 0);
        assert_eq!(*state().selected_device.lock().unwrap(), None);
    }

    #[test]
    #[serial]
    fn set_config_json_keeps_the_shortcut_when_the_new_one_cannot_be_bound() {
        ensure_test_state();
        let good = CString::new(r#"{"shortcut":"ctrl+shift+x"}"#).unwrap();
        assert_eq!(unsafe { dimmy_set_config_json(good.as_ptr()) }, 0);
        for bad in [r#"{"shortcut":"F9"}"#, r#"{"shortcut":""}"#] {
            let bad = CString::new(bad).unwrap();
            assert_eq!(unsafe { dimmy_set_config_json(bad.as_ptr()) }, 0);
            assert_eq!(state().shortcut.lock().unwrap().as_str(), "ctrl+shift+x");
        }
    }

    // Sentry RUST-1A: the host passed "F9" and the panic aborted the process.
    #[test]
    #[serial]
    fn hotkey_set_with_a_lone_key_does_not_abort() {
        let f9 = CString::new("F9").unwrap();
        unsafe { dimmy_hotkey_set(f9.as_ptr()) };
        let restore = CString::new("win+alt").unwrap();
        unsafe { dimmy_hotkey_set(restore.as_ptr()) };
    }

    #[test]
    #[serial]
    fn history_save_rejects_bad_input_with_an_rc_instead_of_a_panic() {
        ensure_test_state();
        let en = CString::new("en").unwrap();
        for (text, duration) in [
            ("", 1.0),
            ("   ", 1.0),
            ("hello", f64::NAN),
            ("hello", f64::INFINITY),
            ("hello", -1.0),
        ] {
            let t = CString::new(text).unwrap();
            let rc = unsafe { dimmy_history_save(t.as_ptr(), en.as_ptr(), duration) };
            assert_eq!(rc, -1, "{text:?} {duration}");
        }
        let t = CString::new("hello").unwrap();
        let blank = CString::new("").unwrap();
        assert!(unsafe { dimmy_history_save(t.as_ptr(), blank.as_ptr(), 1.0) } > 0);
    }

    #[test]
    #[serial]
    fn set_config_json_turns_blank_ui_styles_into_defaults() {
        ensure_test_state();
        let json =
            CString::new(r#"{"border_style":"","waveform_style":" ","overlay_position":""}"#)
                .unwrap();
        assert_eq!(unsafe { dimmy_set_config_json(json.as_ptr()) }, 0);
        assert_eq!(state().border_style.lock().unwrap().as_str(), "Rainbow");
        assert_eq!(state().waveform_style.lock().unwrap().as_str(), "Bars");
        assert_eq!(
            state().overlay_position.lock().unwrap().as_str(),
            "Bottom Right"
        );
    }

    #[test]
    #[serial]
    fn set_config_json_applies_language() {
        ensure_test_state();
        let json = CString::new(r#"{"language":"it"}"#).unwrap();
        let result = unsafe { dimmy_set_config_json(json.as_ptr()) };
        assert_eq!(result, 0, "valid JSON should return 0");

        let lang = state().language.lock().unwrap().clone();
        assert_eq!(lang, "it");

        // Restore
        let restore = CString::new(r#"{"language":"en"}"#).unwrap();
        unsafe { dimmy_set_config_json(restore.as_ptr()) };
    }

    #[test]
    #[serial]
    fn set_config_json_coerces_invalid_modes_to_safe_defaults() {
        // Audit 2026-07-02: a typo'd mode string used to be stored verbatim
        // and every `== "local"` comparison silently flipped the user onto
        // the wrong backend (AUDIO-004 class). The allow-list coerces.
        ensure_test_state();
        let json = CString::new(
            r#"{"stt_mode":"locall","llm_mode":"clud","local_stt_backend":"parakeeet"}"#,
        )
        .unwrap();
        assert_eq!(unsafe { dimmy_set_config_json(json.as_ptr()) }, 0);
        assert_eq!(state().stt_mode.lock().unwrap().as_str(), "cloud");
        assert_eq!(state().llm_mode.lock().unwrap().as_str(), "cloud");
        assert_eq!(
            state().local_stt_backend.lock().unwrap().as_str(),
            "whisper"
        );

        // Valid values pass through untouched.
        let json = CString::new(
            r#"{"stt_mode":"local","llm_mode":"local","local_stt_backend":"parakeet"}"#,
        )
        .unwrap();
        assert_eq!(unsafe { dimmy_set_config_json(json.as_ptr()) }, 0);
        assert_eq!(state().stt_mode.lock().unwrap().as_str(), "local");
        assert_eq!(state().llm_mode.lock().unwrap().as_str(), "local");
        assert_eq!(
            state().local_stt_backend.lock().unwrap().as_str(),
            "parakeet"
        );

        // The third local backend, and the variant that goes with it.
        let json = CString::new(
            r#"{"local_stt_backend":"qwen","qwen_asr_model":"Qwen3-ASR-0.6B-Q8_0.gguf"}"#,
        )
        .unwrap();
        assert_eq!(unsafe { dimmy_set_config_json(json.as_ptr()) }, 0);
        // A build without the engine coerces the backend to whisper on the
        // way in, so a config written by a full build cannot leave a lean one
        // failing every chunk. CI lints and tests WITHOUT `local-stt-qwen`,
        // which is exactly the case this arm covers.
        assert_eq!(
            state().local_stt_backend.lock().unwrap().as_str(),
            if crate::qwen_asr::engine_available() {
                "qwen"
            } else {
                "whisper"
            }
        );
        assert_eq!(
            state().qwen_asr_model.lock().unwrap().as_str(),
            "Qwen3-ASR-0.6B-Q8_0.gguf"
        );

        // An unknown variant is refused and the previous one kept, so a
        // stale host never points the loader at a path that is not there.
        let json = CString::new(r#"{"qwen_asr_model":"nope.gguf"}"#).unwrap();
        assert_eq!(unsafe { dimmy_set_config_json(json.as_ptr()) }, 0);
        assert_eq!(
            state().qwen_asr_model.lock().unwrap().as_str(),
            "Qwen3-ASR-0.6B-Q8_0.gguf"
        );

        // Restore the test-state defaults for neighbours.
        let restore = CString::new(
            r#"{"stt_mode":"cloud","llm_mode":"cloud","local_stt_backend":"whisper"}"#,
        )
        .unwrap();
        assert_eq!(unsafe { dimmy_set_config_json(restore.as_ptr()) }, 0);
    }

    #[test]
    #[serial]
    fn set_config_json_null_ptr_returns_neg1() {
        ensure_test_state();
        let result = unsafe { dimmy_set_config_json(std::ptr::null()) };
        assert_eq!(result, -1);
    }

    #[test]
    #[serial]
    fn set_config_json_malformed_json_returns_neg1() {
        ensure_test_state();
        let bad = CString::new("not json at all {{{").unwrap();
        let result = unsafe { dimmy_set_config_json(bad.as_ptr()) };
        assert_eq!(result, -1, "malformed JSON must return -1");
    }

    // ── LLM key reload + per-provider preservation tests ────────────
    //
    // These tests pin the contract the user complained about:
    //   1) Switching LLM provider in the UI must surface the key already
    //      stored for that provider, not "lose" it.
    //   2) Toggling `llm_use_same_key` must NEVER delete a per-provider
    //      key from the keystore — it only changes which key the dispatch
    //      uses at runtime.
    //   3) `get_config_json` must report `has_llm_<provider>_key` for each
    //      provider so the UI can update the green badge on dropdown
    //      change without saving first.
    //
    // The keystore is seeded via `replace_cache_for_testing` which
    // bypasses disk writes — running the test suite must not touch the
    // developer's real `~/.config/dimmy/keys.enc`.

    const ANTHROPIC_URL: &str = "https://api.anthropic.com/v1/messages";
    const OPENAI_URL: &str = "https://api.openai.com/v1/chat/completions";

    #[test]
    #[serial]
    fn set_config_json_reloads_llm_key_when_provider_url_changes() {
        ensure_test_state();
        // Seed: Anthropic LLM key in keystore, no OpenAI LLM key.
        state().key_store.replace_cache_for_testing(&[(
            KeyringScope::Llm(Provider::Anthropic),
            "sk-ant-seeded-test",
        )]);
        // Reset in-memory state so the reload is observable.
        if let Ok(mut k) = state().llm_api_key.lock() {
            *k = None;
        }
        if let Ok(mut u) = state().llm_api_url.lock() {
            *u = OPENAI_URL.to_string();
        }

        // UI sends the URL change without a key (PasswordBox empty).
        let json = format!(r#"{{"llm_api_url":"{}"}}"#, ANTHROPIC_URL);
        let c = CString::new(json).unwrap();
        let rc = unsafe { dimmy_set_config_json(c.as_ptr()) };
        assert_eq!(rc, 0, "valid JSON should return 0");

        let loaded = state().llm_api_key.lock().unwrap().clone();
        assert_eq!(
            loaded.as_deref(),
            Some("sk-ant-seeded-test"),
            "switching to Anthropic URL must reload the stored Anthropic key"
        );
    }

    #[test]
    #[serial]
    fn set_config_json_use_same_key_toggle_does_not_delete_stored_llm_key() {
        ensure_test_state();
        // Seed Anthropic key + point state at Anthropic.
        state().key_store.replace_cache_for_testing(&[(
            KeyringScope::Llm(Provider::Anthropic),
            "sk-ant-must-survive",
        )]);
        if let Ok(mut u) = state().llm_api_url.lock() {
            *u = ANTHROPIC_URL.to_string();
        }

        // Toggle use_same_key=true (PasswordBox hidden in UI → no key sent).
        let json = format!(
            r#"{{"llm_use_same_key":true,"llm_api_url":"{}"}}"#,
            ANTHROPIC_URL
        );
        let c = CString::new(json).unwrap();
        let rc = unsafe { dimmy_set_config_json(c.as_ptr()) };
        assert_eq!(rc, 0);

        // Anthropic key must STILL be in keystore (not deleted by toggle).
        assert!(
            state()
                .key_store
                .has_key(KeyringScope::Llm(Provider::Anthropic), false),
            "use_same_key=true must NOT delete the Anthropic LLM key"
        );

        // Now toggle back off — key should still load when revisiting URL.
        let json2 = format!(
            r#"{{"llm_use_same_key":false,"llm_api_url":"{}"}}"#,
            ANTHROPIC_URL
        );
        let c2 = CString::new(json2).unwrap();
        let rc2 = unsafe { dimmy_set_config_json(c2.as_ptr()) };
        assert_eq!(rc2, 0);

        let loaded = state().llm_api_key.lock().unwrap().clone();
        assert_eq!(
            loaded.as_deref(),
            Some("sk-ant-must-survive"),
            "toggling use_same_key off and re-applying URL must restore the per-provider key"
        );
    }

    #[test]
    #[serial]
    fn set_config_json_switching_providers_preserves_each_key() {
        ensure_test_state();
        state().key_store.replace_cache_for_testing(&[
            (KeyringScope::Llm(Provider::Anthropic), "sk-ant-aaa"),
            (KeyringScope::Llm(Provider::OpenAI), "sk-oai-bbb"),
        ]);

        // Anthropic → OpenAI → Anthropic round-trip; each step must
        // surface the right key, neither overwrite the other.
        for (url, expected) in &[
            (ANTHROPIC_URL, "sk-ant-aaa"),
            (OPENAI_URL, "sk-oai-bbb"),
            (ANTHROPIC_URL, "sk-ant-aaa"),
        ] {
            let json = format!(r#"{{"llm_api_url":"{}"}}"#, url);
            let c = CString::new(json).unwrap();
            let rc = unsafe { dimmy_set_config_json(c.as_ptr()) };
            assert_eq!(rc, 0, "set_config_json must succeed for {}", url);

            let loaded = state().llm_api_key.lock().unwrap().clone();
            assert_eq!(
                loaded.as_deref(),
                Some(*expected),
                "switching to {} should surface {}",
                url,
                expected
            );
        }

        // Both keystore entries still intact at the end.
        assert!(state()
            .key_store
            .has_key(KeyringScope::Llm(Provider::Anthropic), false));
        assert!(state()
            .key_store
            .has_key(KeyringScope::Llm(Provider::OpenAI), false));
    }

    #[test]
    #[serial]
    fn get_config_json_reports_per_provider_has_llm_keys() {
        ensure_test_state();
        // Seed: only Anthropic LLM has a key.
        state()
            .key_store
            .replace_cache_for_testing(&[(KeyringScope::Llm(Provider::Anthropic), "sk-ant-only")]);

        let mut buf = vec![0u8; 8192];
        let ptr = buf.as_mut_ptr() as *mut c_char;
        let len = dimmy_get_config_json(ptr, 8192);
        assert!(len > 0, "get_config_json should produce output");

        let json_str = unsafe { CStr::from_ptr(ptr).to_str().unwrap() };
        let v: serde_json::Value = serde_json::from_str(json_str).expect("config JSON must parse");

        assert_eq!(
            v["has_llm_anthropic_key"], true,
            "Anthropic LLM seeded → should report true"
        );
        assert_eq!(
            v["has_llm_openai_key"], false,
            "OpenAI LLM not seeded → should report false"
        );
        assert_eq!(v["has_llm_groq_key"], false);
        assert_eq!(v["has_llm_gemini_key"], false);
        assert_eq!(v["has_llm_openrouter_key"], false);
        assert_eq!(v["has_llm_custom_key"], false);
    }

    // ── dimmy_list_devices_json tests ───────────────────────────────

    #[test]
    #[serial]
    fn list_devices_json_returns_valid_json_array() {
        ensure_test_state();
        let mut buf = vec![0u8; 4096];
        let ptr = buf.as_mut_ptr() as *mut c_char;
        let len = dimmy_list_devices_json(ptr, 4096);
        assert!(len >= 2, "should return at least '[]'");

        let json_str = unsafe { CStr::from_ptr(ptr).to_str().unwrap() };
        let parsed: serde_json::Value =
            serde_json::from_str(json_str).expect("device list must be valid JSON");
        assert!(parsed.is_array(), "must be a JSON array");
    }

    // ── dimmy_set_event_callback tests ──────────────────────────────

    #[test]
    #[serial]
    fn set_event_callback_replaces_previous() {
        extern "C" fn cb1(_: *const c_char) {}
        extern "C" fn cb2(_: *const c_char) {}

        dimmy_set_event_callback(cb1);
        let first = EVENT_CALLBACK.lock().unwrap().unwrap() as usize;

        dimmy_set_event_callback(cb2);
        let second = EVENT_CALLBACK.lock().unwrap().unwrap() as usize;

        assert_ne!(first, second, "callback should be replaced");

        // Cleanup
        if let Ok(mut guard) = EVENT_CALLBACK.lock() {
            *guard = None;
        }
    }

    // ── meeting_state event tests ──────────────────────────────────
    // Replaces the 500 ms `_meetingStatePollTimer` (Win) / 0.5 s
    // `meetingStatePollTimer` (Mac) on the pill. Each meeting state
    // transition fires a `meeting_state` envelope so the host UI
    // updates exactly when state changes — no wasted FFI calls per
    // second when nothing's happening, and no perceived latency.

    use std::sync::OnceLock as TestOnceLock;

    fn captured_events_slot() -> &'static Mutex<Vec<String>> {
        static SLOT: TestOnceLock<Mutex<Vec<String>>> = TestOnceLock::new();
        SLOT.get_or_init(|| Mutex::new(Vec::new()))
    }

    extern "C" fn capture_event_to_slot(json_ptr: *const c_char) {
        if json_ptr.is_null() {
            return;
        }
        let cstr = unsafe { CStr::from_ptr(json_ptr) };
        if let Ok(s) = cstr.to_str() {
            if let Ok(mut v) = captured_events_slot().lock() {
                v.push(s.to_string());
            }
        }
    }

    pub(crate) fn reset_event_capture() {
        if let Ok(mut v) = captured_events_slot().lock() {
            v.clear();
        }
        dimmy_set_event_callback(capture_event_to_slot);
    }

    pub(crate) fn drain_event_capture() -> Vec<String> {
        let out = captured_events_slot()
            .lock()
            .map(|v| v.clone())
            .unwrap_or_default();
        if let Ok(mut guard) = EVENT_CALLBACK.lock() {
            *guard = None;
        }
        out
    }

    fn last_meeting_state_event(events: &[String]) -> Option<(bool, bool)> {
        for ev in events.iter().rev() {
            let v: serde_json::Value = match serde_json::from_str(ev) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if v.get("event").and_then(|e| e.as_str()) == Some("meeting_state") {
                let p = v.get("payload")?;
                let active = p.get("active")?.as_bool()?;
                let paused = p.get("paused")?.as_bool()?;
                return Some((active, paused));
            }
        }
        None
    }

    #[test]
    #[serial]
    fn emit_meeting_state_event_emits_envelope_on_running() {
        reset_event_capture();
        emit_meeting_state_event(true, false);
        let events = drain_event_capture();
        let state =
            last_meeting_state_event(&events).expect("meeting_state event must be in the capture");
        assert_eq!(state, (true, false), "running ⇒ active=true, paused=false");
    }

    // ── Long-dictation guardrail vs stale meeting buffer ───────────
    // `dimmy_meeting_stop` takes MEETING before the shared buffer is
    // cleared, so a meeting-inactive gate alone saw a stale >10-min
    // meeting buffer during every long-meeting stop and emitted a
    // spurious dictation.long_warning + dictation.max_duration pair
    // (2026-07-03). The gate must require a LIVE dictation.

    #[test]
    #[serial]
    fn guardrail_ignores_stale_meeting_buffer_and_fires_only_for_live_dictation() {
        ensure_test_state();
        reset_event_capture();

        // >10 min of samples in the shared buffer, MEETING none, NO
        // dictation live — the exact post-meeting-stop state.
        let big = vec![0f32; 601 * crate::audio::MEETING_CANONICAL_RATE as usize];
        let buffer = Arc::new(Mutex::new(big));
        let secondary: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
        let gain = Arc::new(std::sync::atomic::AtomicU32::new(1.0f32.to_bits()));
        let lgain = Arc::new(std::sync::atomic::AtomicU32::new(1.0f32.to_bits()));
        if let Ok(mut r) = state().recording.lock() {
            *r = false;
        }
        // No AudioCommand::Start is ever sent: the worker only runs its
        // 1 s heartbeat (no cpal device is touched — CI-safe).
        //
        // DEFLAKED (2026-07-05): assertions are keyed to OBSERVED
        // heartbeat ticks (audio::HEARTBEAT_TICKS), not wall-clock
        // sleeps. The old fixed 2500/1800 ms windows raced the 1 s
        // heartbeat on loaded runners.
        use std::sync::atomic::Ordering as AOrd;
        let wait_ticks = |from: u64, n: u64| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while crate::audio::HEARTBEAT_TICKS.load(AOrd::Relaxed) < from + n {
                assert!(
                    std::time::Instant::now() < deadline,
                    "audio worker heartbeat never ticked {} times",
                    n
                );
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        };
        let ticks0 = crate::audio::HEARTBEAT_TICKS.load(AOrd::Relaxed);
        let tx = crate::audio::spawn_audio_thread(buffer.clone(), secondary, gain, lgain);

        // Negative half: after >=2 full heartbeats with NO live
        // dictation, the guardrail must not have fired.
        wait_ticks(ticks0, 2);
        let quiet = captured_events_slot()
            .lock()
            .map(|v| v.clone())
            .unwrap_or_default();
        assert!(
            !quiet
                .iter()
                .any(|e| e.contains("dictation.long_warning")
                    || e.contains("dictation.max_duration")),
            "guardrail fired on a stale meeting buffer with no live dictation: {:?}",
            quiet
        );

        // Positive half: same giant buffer, dictation now live → both
        // thresholds fire on the next tick (both latches are cold).
        // Poll with a generous deadline, pass as soon as both arrive.
        if let Ok(mut r) = state().recording.lock() {
            *r = true;
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let both = loop {
            let events = captured_events_slot()
                .lock()
                .map(|v| v.clone())
                .unwrap_or_default();
            let warn = events.iter().any(|e| e.contains("dictation.long_warning"));
            let cap = events.iter().any(|e| e.contains("dictation.max_duration"));
            if warn && cap {
                break true;
            }
            if std::time::Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        if let Ok(mut r) = state().recording.lock() {
            *r = false;
        }
        let events = drain_event_capture();
        drop(tx); // channel disconnect → worker thread exits
        assert!(
            both,
            "live dictation past the thresholds must emit both long_warning and max_duration: {:?}",
            events
        );
    }

    #[test]
    #[serial]
    fn dictation_recording_active_tracks_the_recording_flag() {
        ensure_test_state();
        if let Ok(mut r) = state().recording.lock() {
            *r = false;
        }
        assert!(!dictation_recording_active());
        if let Ok(mut r) = state().recording.lock() {
            *r = true;
        }
        assert!(dictation_recording_active());
        if let Ok(mut r) = state().recording.lock() {
            *r = false;
        }
    }

    /// The config snapshot must NEVER enumerate the audio HAL: a live
    /// CoreAudio enumeration during meeting-stream teardown wedged the
    /// post-meeting recap forever on macOS 26.x (2026-07-03). Devices
    /// come from the init-seeded cache.
    #[test]
    #[serial]
    fn config_json_devices_come_from_cache_not_live_hal() {
        ensure_test_state();
        crate::audio::set_cached_input_devices_for_test(vec!["Cache Mic".to_string()]);
        let mut buf = vec![0u8; 1 << 16];
        let len = dimmy_get_config_json(buf.as_mut_ptr() as *mut c_char, buf.len() as c_int);
        assert!(len > 0, "config json must serialize");
        let json: serde_json::Value =
            serde_json::from_slice(&buf[..len as usize]).expect("config json must parse");
        assert_eq!(
            json["devices"],
            serde_json::json!(["Cache Mic"]),
            "devices must come from the cache, not a live HAL enumeration"
        );
    }

    /// Meeting stop must release the whole-meeting capture buffers —
    /// they held 0.6-1.3 GB after every long meeting.
    #[test]
    #[serial]
    fn a_released_meeting_frees_the_capture_buffers() {
        ensure_test_state();
        let st = state();
        let claim = crate::capture::claim_meeting().expect("capture idle in tests");
        if let Ok(mut b) = st.audio_buffer.lock() {
            b.extend_from_slice(&[0.1f32; 1000]);
        }
        if let Ok(mut b) = st.audio_buffer_secondary.lock() {
            b.extend_from_slice(&[0.2f32; 1000]);
        }
        assert!(crate::capture::meeting_released(
            claim,
            &[&st.audio_buffer, &st.audio_buffer_secondary]
        ));
        assert_eq!(st.audio_buffer.lock().unwrap().len(), 0);
        assert_eq!(st.audio_buffer_secondary.lock().unwrap().len(), 0);
        assert_eq!(
            st.audio_buffer.lock().unwrap().capacity(),
            0,
            "heap must be reclaimed, not just truncated"
        );
    }

    /// 2026-11-09 report: a dictation started while a meeting was wrapping
    /// up was wiped by the meeting's final buffer clear.
    #[test]
    #[serial]
    fn a_dictation_after_the_meeting_audio_is_saved_keeps_its_audio() {
        ensure_test_state();
        let st = state();
        let claim = crate::capture::claim_meeting().expect("capture idle in tests");
        crate::capture::meeting_stopping(claim);
        // Still writing out its tail: a dictation must wait.
        assert_eq!(
            crate::capture::claim_dictation(),
            Err(crate::capture::Busy::MeetingDraining)
        );
        // The worker's audio is on disk: it hands the capture back.
        assert!(crate::capture::meeting_released(claim, &[&st.audio_buffer]));
        let dictation = crate::capture::claim_dictation().expect("free after the release");
        if let Ok(mut b) = st.audio_buffer.lock() {
            b.extend_from_slice(&[0.3f32; 480]);
        }
        // The stop's backstop runs after the transcriber join: it must not
        // touch a capture someone else now holds.
        assert!(!crate::capture::meeting_released(
            claim,
            &[&st.audio_buffer]
        ));
        assert_eq!(
            st.audio_buffer.lock().unwrap().len(),
            480,
            "dictation audio kept"
        );
        assert_eq!(
            crate::capture::owner(),
            crate::capture::Owner::Dictation { id: dictation }
        );
        crate::capture::release_dictation();
        st.audio_buffer.lock().unwrap().clear();
    }

    /// 2026-11-09 sweep: a realtime socket that failed mid-dictation left
    /// the partial live text as the final transcript, and everything said
    /// after it was lost although its audio was recorded.
    #[test]
    fn a_failed_stream_hands_the_dictation_to_batch() {
        let partial = Some("the first half".to_string());
        assert_eq!(
            live_final_to_keep(partial.clone(), None, false).as_deref(),
            Some("the first half")
        );
        assert_eq!(live_final_to_keep(partial, None, true), None, "batch STT");
    }

    /// A crash leaves the `.recording` marker: the meeting is reported once,
    /// marked interrupted, and keeps its other fields; a title set through
    /// the core goes through the same atomic writer.
    #[test]
    #[serial]
    fn an_interrupted_meeting_is_reported_once_and_can_be_renamed() {
        ensure_test_state();
        let base = crate::meetings_dir().expect("meetings dir in tests");
        let dir = base.join(format!("interrupted-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("meta.json"), r#"{"started_at": 7.5}"#).unwrap();
        std::fs::write(dir.join(".recording"), "1").unwrap();
        let dir_s = dir.to_string_lossy().to_string();

        let recover = || -> Vec<serde_json::Value> {
            let mut out = vec![0 as c_char; 64 * 1024];
            let n =
                unsafe { dimmy_meeting_recover_interrupted(out.as_mut_ptr(), out.len() as c_int) };
            assert!(n > 0);
            let s = unsafe { CStr::from_ptr(out.as_ptr()) }
                .to_str()
                .unwrap()
                .to_string();
            serde_json::from_str(&s).unwrap()
        };
        let first = recover();
        assert!(
            first.iter().any(|m| m["dir"] == dir_s.as_str()),
            "{first:?}"
        );
        assert!(!dir.join(".recording").exists(), "the marker is consumed");
        let second = recover();
        assert!(
            !second.iter().any(|m| m["dir"] == dir_s.as_str()),
            "reported once"
        );

        let meta = || -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(dir.join("meta.json")).unwrap()).unwrap()
        };
        let m = meta();
        assert_eq!(m["stage"], "interrupted");
        assert_eq!(m["transcript"]["status"], "unknown");
        assert_eq!(m["started_at"], 7.5);

        let d = CString::new(dir_s.clone()).unwrap();
        let t = CString::new("  Renamed  ").unwrap();
        assert_eq!(
            unsafe { dimmy_meeting_set_title(d.as_ptr(), t.as_ptr()) },
            0
        );
        let m = meta();
        assert_eq!(m["title"], "Renamed");
        assert_eq!(m["schema"], crate::meeting::META_SCHEMA);
        assert_eq!(m["started_at"], 7.5);
        let bad = CString::new("").unwrap();
        assert_eq!(
            unsafe { dimmy_meeting_set_title(bad.as_ptr(), t.as_ptr()) },
            -1
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A meeting no longer starts under a running dictation: ending that
    /// dictation sent AudioCommand::Stop and the meeting recorded nothing.
    #[test]
    #[serial]
    fn a_meeting_cannot_start_under_a_running_dictation() {
        ensure_test_state();
        let _dictation = crate::capture::claim_dictation().expect("capture idle in tests");
        let mut out = vec![0 as c_char; 256];
        let rc = unsafe { dimmy_meeting_start(out.as_mut_ptr(), out.len() as c_int) };
        assert_eq!(rc, -4, "refused with the dictation code");
        assert!(MEETING.lock().unwrap().is_none());
        crate::capture::release_dictation();
        assert_eq!(crate::capture::owner(), crate::capture::Owner::Idle);
    }

    #[test]
    #[serial]
    fn emit_meeting_state_event_emits_envelope_on_paused() {
        reset_event_capture();
        emit_meeting_state_event(true, true);
        let events = drain_event_capture();
        let state =
            last_meeting_state_event(&events).expect("meeting_state event must be in the capture");
        assert_eq!(state, (true, true), "paused ⇒ active=true, paused=true");
    }

    #[test]
    #[serial]
    fn emit_meeting_state_event_emits_envelope_on_stopped() {
        reset_event_capture();
        emit_meeting_state_event(false, false);
        let events = drain_event_capture();
        let state =
            last_meeting_state_event(&events).expect("meeting_state event must be in the capture");
        assert_eq!(
            state,
            (false, false),
            "stopped ⇒ active=false, paused=false"
        );
    }

    #[test]
    #[serial]
    fn meeting_pause_resume_no_meeting_does_not_emit_event() {
        // Without an active meeting, dimmy_meeting_pause / _resume must
        // be silent no-ops — no event fires (avoids confusing the host
        // UI with bogus "paused" notifications when nothing is running).
        reset_event_capture();
        let pause_rc = dimmy_meeting_pause();
        let resume_rc = dimmy_meeting_resume();
        let events = drain_event_capture();

        assert_eq!(pause_rc, 0, "pause without meeting must return 0");
        assert_eq!(resume_rc, 0, "resume without meeting must return 0");
        assert_eq!(
            last_meeting_state_event(&events),
            None,
            "no meeting_state event should fire on no-op transitions"
        );
    }

    #[test]
    #[serial]
    fn emit_meeting_state_payload_is_valid_json_with_correct_keys() {
        reset_event_capture();
        emit_meeting_state_event(true, true);
        let events = drain_event_capture();
        assert!(!events.is_empty(), "must capture at least one event");
        let v: serde_json::Value =
            serde_json::from_str(&events[events.len() - 1]).expect("envelope must be valid JSON");
        assert_eq!(v["event"], "meeting_state");
        assert_eq!(v["payload"]["active"], true);
        assert_eq!(v["payload"]["paused"], true);
        // Hard-asserts the payload SHAPE the C# / Swift / GTK4 host
        // parsers depend on — drift would silently break the no-poll
        // pill state mirror without surfacing during compilation.
        assert!(
            v["payload"].as_object().unwrap().len() == 2,
            "payload must have exactly active + paused keys"
        );
    }

    // ── Negative space: invalid input returns error codes ──────────

    #[test]
    #[serial]
    fn update_stats_rejects_negative_words() {
        ensure_test_state();
        let result = dimmy_update_stats(-1, 5.0);
        assert_eq!(result, -1, "negative words must return -1");
    }

    #[test]
    #[serial]
    fn update_stats_rejects_negative_secs() {
        ensure_test_state();
        let result = dimmy_update_stats(0, -1.0);
        assert_eq!(result, -1, "negative secs must return -1");
    }

    #[test]
    #[serial]
    fn update_stats_rejects_nan_secs() {
        ensure_test_state();
        let result = dimmy_update_stats(0, f64::NAN);
        assert_eq!(result, -1, "NaN secs must return -1");
    }

    #[test]
    #[serial]
    fn update_stats_rejects_inf_secs() {
        ensure_test_state();
        let result = dimmy_update_stats(0, f64::INFINITY);
        assert_eq!(result, -1, "Inf secs must return -1");
    }

    #[test]
    #[serial]
    fn cycle_style_ignores_zero_direction() {
        ensure_test_state();
        let before = *state().llm_style.lock().unwrap();
        dimmy_cycle_llm_style(0);
        let after = *state().llm_style.lock().unwrap();
        assert_eq!(
            before, after,
            "style should not change on invalid direction"
        );
    }

    #[test]
    #[serial]
    fn cycle_tone_ignores_invalid_direction() {
        ensure_test_state();
        let before = *state().llm_tone.lock().unwrap();
        dimmy_cycle_llm_tone(5);
        let after = *state().llm_tone.lock().unwrap();
        assert_eq!(before, after, "tone should not change on invalid direction");
    }

    #[test]
    #[serial]
    fn get_amplitude_handles_nan_in_buffer() {
        ensure_test_state();
        if let Ok(mut b) = state().audio_buffer.lock() {
            b.clear();
            b.extend_from_slice(&[0.1, f32::NAN, 0.3]);
        }
        let amp = dimmy_get_amplitude();
        // NaN should be filtered out, peak = max(0.1, 0.3) = 0.3
        assert!(
            (amp - 0.3).abs() < 0.001,
            "NaN should be filtered, got {}",
            amp
        );
    }

    #[test]
    #[serial]
    fn get_amplitude_handles_all_nan_buffer() {
        ensure_test_state();
        if let Ok(mut b) = state().audio_buffer.lock() {
            b.clear();
            b.extend_from_slice(&[f32::NAN, f32::NAN, f32::NAN]);
        }
        let amp = dimmy_get_amplitude();
        assert_eq!(amp, 0.0, "all-NaN buffer should return 0.0");
    }

    #[test]
    #[serial]
    fn stop_recording_rejects_null_buffer() {
        ensure_test_state();
        // Make sure not recording so it doesn't try to actually transcribe
        if let Ok(mut r) = state().recording.lock() {
            *r = false;
        }
        let result = dimmy_stop_recording(std::ptr::null_mut(), 100);
        assert_eq!(result, -1, "null buffer must return -1");
    }

    #[test]
    #[serial]
    fn stop_recording_rejects_zero_length() {
        ensure_test_state();
        if let Ok(mut r) = state().recording.lock() {
            *r = false;
        }
        let mut buf = vec![0u8; 64];
        let result = dimmy_stop_recording(buf.as_mut_ptr() as *mut c_char, 0);
        assert_eq!(result, -1, "zero buf_len must return -1");
    }

    // ── dimmy_process_with_llm tests ────────────────────────────────

    #[test]
    #[serial]
    fn process_with_llm_rejects_null_text() {
        ensure_test_state();
        let mut buf = vec![0u8; 1024];
        let result = unsafe {
            dimmy_process_with_llm(
                std::ptr::null(),
                buf.as_mut_ptr() as *mut c_char,
                buf.len() as c_int,
            )
        };
        assert_eq!(result, -1, "null text_ptr must return -1");
    }

    #[test]
    #[serial]
    fn process_with_llm_rejects_null_buffer() {
        ensure_test_state();
        let text = CString::new("hello world").unwrap();
        let result = unsafe { dimmy_process_with_llm(text.as_ptr(), std::ptr::null_mut(), 1024) };
        assert_eq!(result, -1, "null out_buf must return -1");
    }

    #[test]
    #[serial]
    fn process_with_llm_rejects_zero_buf_len() {
        ensure_test_state();
        let text = CString::new("hello world").unwrap();
        let mut buf = vec![0u8; 64];
        let result =
            unsafe { dimmy_process_with_llm(text.as_ptr(), buf.as_mut_ptr() as *mut c_char, 0) };
        assert_eq!(result, -1, "zero buf_len must return -1");
    }

    #[test]
    #[serial]
    fn process_with_llm_empty_text_returns_empty() {
        ensure_test_state();
        let text = CString::new("").unwrap();
        let mut buf = vec![0u8; 1024];
        let result = unsafe {
            dimmy_process_with_llm(
                text.as_ptr(),
                buf.as_mut_ptr() as *mut c_char,
                buf.len() as c_int,
            )
        };
        assert_eq!(result, 0, "empty text should return 0 length");
    }

    #[test]
    #[serial]
    fn process_with_llm_passthrough_when_disabled() {
        ensure_test_state();
        // Ensure LLM is disabled
        if let Ok(mut e) = state().llm_enabled.lock() {
            *e = false;
        }
        if let Ok(mut s) = state().llm_style.lock() {
            *s = crate::llm::LlmStyle::Off;
        }

        let input = "Hello world, this is a test.";
        let text = CString::new(input).unwrap();
        let mut buf = vec![0u8; 1024];
        let result = unsafe {
            dimmy_process_with_llm(
                text.as_ptr(),
                buf.as_mut_ptr() as *mut c_char,
                buf.len() as c_int,
            )
        };
        assert!(result > 0, "should return positive length");
        let output = unsafe {
            CStr::from_ptr(buf.as_ptr() as *const c_char)
                .to_str()
                .unwrap()
        };
        assert_eq!(output, input, "disabled LLM should pass through unchanged");
    }

    #[test]
    #[serial]
    fn process_with_llm_passthrough_when_style_off() {
        ensure_test_state();
        // Enable LLM but set style to Off
        if let Ok(mut e) = state().llm_enabled.lock() {
            *e = true;
        }
        if let Ok(mut s) = state().llm_style.lock() {
            *s = crate::llm::LlmStyle::Off;
        }

        let input = "Test passthrough with style off";
        let text = CString::new(input).unwrap();
        let mut buf = vec![0u8; 1024];
        let result = unsafe {
            dimmy_process_with_llm(
                text.as_ptr(),
                buf.as_mut_ptr() as *mut c_char,
                buf.len() as c_int,
            )
        };
        assert!(result > 0);
        let output = unsafe {
            CStr::from_ptr(buf.as_ptr() as *const c_char)
                .to_str()
                .unwrap()
        };
        assert_eq!(output, input, "style=Off should pass through unchanged");

        // Cleanup
        if let Ok(mut e) = state().llm_enabled.lock() {
            *e = false;
        }
    }

    #[test]
    #[serial]
    fn process_with_llm_graceful_no_key() {
        ensure_test_state();
        // Enable LLM with a real style but remove the key
        if let Ok(mut e) = state().llm_enabled.lock() {
            *e = true;
        }
        if let Ok(mut s) = state().llm_style.lock() {
            *s = crate::llm::LlmStyle::Professional;
        }
        if let Ok(mut k) = state().llm_use_same_key.lock() {
            *k = true;
        }
        let old_key = state().api_key.lock().unwrap().take();

        let input = "Graceful degradation test";
        let text = CString::new(input).unwrap();
        let mut buf = vec![0u8; 1024];
        let result = unsafe {
            dimmy_process_with_llm(
                text.as_ptr(),
                buf.as_mut_ptr() as *mut c_char,
                buf.len() as c_int,
            )
        };

        // Should return original text (graceful degradation)
        assert!(result > 0, "should still return text on no-key");
        let output = unsafe {
            CStr::from_ptr(buf.as_ptr() as *const c_char)
                .to_str()
                .unwrap()
        };
        assert_eq!(output, input, "no key → return original text");

        // Restore
        *state().api_key.lock().unwrap() = old_key;
        if let Ok(mut e) = state().llm_enabled.lock() {
            *e = false;
        }
        if let Ok(mut s) = state().llm_style.lock() {
            *s = crate::llm::LlmStyle::Off;
        }
    }

    // ── dimmy_check_audio_health tests ────────────────────────────────

    #[test]
    #[serial]
    fn check_audio_health_rejects_null_buffer() {
        ensure_test_state();
        let result = dimmy_check_audio_health(std::ptr::null_mut(), 100);
        assert_eq!(result, -1, "null buffer must return -1");
    }

    #[test]
    #[serial]
    fn check_audio_health_returns_valid_json() {
        ensure_test_state();
        let mut buf = vec![0u8; 4096];
        let result = dimmy_check_audio_health(buf.as_mut_ptr() as *mut c_char, buf.len() as c_int);
        assert!(
            result >= 0,
            "should return non-negative length, got {}",
            result
        );
        if result > 0 {
            let output = unsafe {
                CStr::from_ptr(buf.as_ptr() as *const c_char)
                    .to_str()
                    .unwrap()
            };
            let parsed: serde_json::Value = serde_json::from_str(output)
                .expect("dimmy_check_audio_health must return valid JSON");
            assert!(
                parsed["has_devices"].is_boolean(),
                "JSON must have has_devices boolean"
            );
            assert!(
                parsed["device_count"].is_number(),
                "JSON must have device_count number"
            );
            assert!(
                parsed["can_open_stream"].is_boolean(),
                "JSON must have can_open_stream boolean"
            );
        }
    }

    // ── dimmy_shutdown tests ──────────────────────────────────────────

    #[test]
    #[serial]
    fn shutdown_clears_recording_flag() {
        ensure_test_state();
        // Set recording to true, then shutdown should clear it
        if let Ok(mut r) = state().recording.lock() {
            *r = true;
        }
        dimmy_shutdown();
        let recording = state().recording.lock().map(|r| *r).unwrap_or(true);
        assert!(!recording, "recording flag must be false after shutdown");
    }

    // ── Meeting-pause FFI surface ────────────────────────────────────
    // These mirror the integration test in tests/meeting_pause_resume.rs
    // but at the lib-test level so they run without the dylib link
    // shenanigans. Coverage for the FFI return-code contract:
    //   1  → state actually flipped (was running, now paused; or vice
    //        versa)
    //   0  → no-op (already in target state, or no meeting active)
    //  -1  → internal lock failure (not exercised here)

    #[test]
    #[serial]
    fn meeting_pause_no_op_without_meeting() {
        ensure_test_state();
        // Defensive cleanup in case a prior test left a session.
        if let Ok(mut g) = MEETING.lock() {
            *g = None;
        }
        assert_eq!(dimmy_meeting_is_active(), 0, "no meeting active to start");
        assert_eq!(dimmy_meeting_pause(), 0, "pause without meeting → 0");
        assert_eq!(dimmy_meeting_resume(), 0, "resume without meeting → 0");
        assert_eq!(
            dimmy_meeting_is_paused(),
            0,
            "is_paused without meeting → 0"
        );
    }

    /// Re-transcribing a whole meeting is the heaviest thing Dimmy does, and
    /// it runs right after a stop: exactly when the next call is starting.
    /// Two passes of a large model on one machine is how the gap between two
    /// meetings froze a Mac (2026-09-29). A recording in progress has the
    /// machine; the pass steps aside and the caller keeps the live transcript.
    #[test]
    #[serial]
    fn retranscribe_steps_aside_while_a_meeting_records() {
        ensure_test_state();
        if let Ok(mut g) = MEETING.lock() {
            *g = None;
        }
        use crate::audio::AudioSource;
        use crate::meeting::{MeetingSession, SttSnapshot};
        use std::sync::Arc;

        let past = std::env::temp_dir().join(format!("dimmy-retx-{}", std::process::id()));
        std::fs::create_dir_all(&past).unwrap();
        let wav = crate::audio::encode_wav(&vec![0.05f32; 16_000 * 2], 16_000).unwrap();
        std::fs::write(past.join("audio_mic.wav"), wav).unwrap();

        let stt = SttSnapshot {
            mode: "cloud".to_string(),
            api_url: "https://test.invalid/".to_string(),
            api_model: "x".to_string(),
            api_key: Some("x".to_string()),
            prompt: String::new(),
            local_model: String::new(),
            local_backend: "whisper".to_string(),
            language: "en".to_string(),
            chunk_secs: Some(15.0),
            preprocessing_enabled: true,
            speaker_labels: false,
        };
        let primary: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
        let secondary: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
        let session = match MeetingSession::start(
            primary,
            secondary,
            48_000,
            48_000,
            AudioSource::Mix,
            stt,
        ) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[skip] start failed: {e}");
                return;
            }
        };
        if let Ok(mut g) = MEETING.lock() {
            *g = Some(session);
        }

        let dir = CString::new(past.to_string_lossy().as_bytes()).unwrap();
        let mut out = vec![0 as c_char; 4096];
        let rc = unsafe {
            dimmy_meeting_retranscribe(dir.as_ptr(), out.as_mut_ptr(), out.len() as c_int)
        };

        let session = MEETING.lock().ok().and_then(|mut g| g.take());
        if let Some(s) = session {
            let _ = s.stop();
        }
        let _ = std::fs::remove_dir_all(&past);
        assert_eq!(
            rc, -7,
            "a re-transcription ran while a meeting was recording"
        );
    }

    #[test]
    #[serial]
    fn start_recording_blocked_when_meeting_active() {
        ensure_test_state();
        // Drop any leftover MEETING from prior tests that touched it.
        if let Ok(mut g) = MEETING.lock() {
            *g = None;
        }
        // Inject a fake meeting session into the global slot via the
        // public start path with a cloud STT snapshot; we tear it down
        // immediately after the assert so other tests aren't affected.
        use crate::audio::AudioSource;
        use crate::meeting::{MeetingSession, SttSnapshot};
        use std::sync::Arc;
        let stt = SttSnapshot {
            mode: "cloud".to_string(),
            api_url: "https://test.invalid/".to_string(),
            api_model: "x".to_string(),
            api_key: Some("x".to_string()),
            prompt: String::new(),
            local_model: String::new(),
            local_backend: "whisper".to_string(),
            language: "en".to_string(),
            chunk_secs: Some(15.0),
            preprocessing_enabled: true,
            speaker_labels: false,
        };
        let primary: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
        let secondary: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
        let session = match MeetingSession::start(
            primary,
            secondary,
            48_000,
            48_000,
            AudioSource::Mix,
            stt,
        ) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[skip] start failed: {e}");
                return;
            }
        };
        if let Ok(mut g) = MEETING.lock() {
            *g = Some(session);
        }

        // Now meeting is "active" — dimmy_start_recording must return
        // -7 immediately.
        let rc = dimmy_start_recording();
        // Restore: stop the meeting before checking so we don't leak.
        let session = MEETING.lock().ok().and_then(|mut g| g.take());
        if let Some(s) = session {
            let _ = s.stop();
        }
        assert_eq!(
            rc, -7,
            "dimmy_start_recording must return -7 when a meeting is active"
        );
    }
}

/// Best-effort description of the graphics device, for the onboarding
/// local-vs-cloud decision and the GPU diagnostics card. JSON:
///
/// ```json
/// {"name":"NVIDIA T600 Laptop GPU","vram_mb":4096,"dedicated":true,
///  "apple_silicon":false,"fitness":"good","line":"NVIDIA T600 · 4 GB — …"}
/// ```
///
/// `fitness` is one of good / tight / poor / unknown and answers only
/// whether the shipped models FIT — never how fast they will be. See
/// `hardware.rs` for why that distinction is load-bearing. `line` is
/// absent when there is nothing honest to say, and the host then renders
/// no line rather than a placeholder.
#[no_mangle]
pub extern "C" fn dimmy_hardware_json(out_buf: *mut c_char, buf_len: c_int) -> c_int {
    let info = crate::hardware::detect();
    let fitness = match crate::hardware::assess(&info) {
        crate::hardware::LocalFitness::Good => "good",
        crate::hardware::LocalFitness::Tight => "tight",
        crate::hardware::LocalFitness::Poor => "poor",
        crate::hardware::LocalFitness::Unknown => "unknown",
    };
    let json = serde_json::json!({
        "name": info.name,
        "vram_mb": info.vram_mb,
        "dedicated": info.dedicated,
        "apple_silicon": info.apple_silicon,
        "fitness": fitness,
        "line": crate::hardware::summary_line(&info),
    });
    let s = serde_json::to_string(&json).unwrap_or_else(|_| "{}".to_string());
    write_to_buf(&s, out_buf, buf_len)
}

// ── Calendar context ─────────────────────────────────────────────────
//
// Ties a recording to the invite it came from, so the recap can name who
// was in the room. Every entry degrades to "no context" rather than to an
// error: the calendar is an enrichment, and a recap that failed because a
// connector was unauthorised would be a far worse product than one with no
// attendee list. See `crate::calendar` for why this borrows the user's own
// `claude` CLI instead of owning an OAuth.

/// Read `started_at` / `ended_at` out of a meeting's `meta.json`.
/// `ended_at` is absent while the recording is still running.
fn meeting_window(dir: &std::path::Path) -> Option<(i64, Option<i64>)> {
    let raw = std::fs::read_to_string(dir.join("meta.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let started = v["started_at"].as_f64()? as i64;
    let ended = v["ended_at"].as_f64().map(|f| f as i64).filter(|e| *e > 0);
    Some((started, ended))
}

fn calendar_now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Is calendar context usable right now? `{"available":bool,"reason":str}`.
///
/// SLOW — the probe spawns a CLI turn, so hosts must call this off the UI
/// thread. It is cheap in tokens (it asks only for tool names, never for
/// calendar data) but it is not instant.
///
/// # Safety
/// `out_buf` must point to at least `buf_len` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_calendar_status(out_buf: *mut c_char, buf_len: c_int) -> c_int {
    if out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    let enabled = state()
        .calendar_context_enabled
        .lock()
        .map(|b| *b)
        .unwrap_or(false);
    if !enabled {
        let json = r#"{"available":false,"reason":"disabled"}"#;
        return write_to_buf(json, out_buf, buf_len);
    }
    let status = crate::calendar::probe_connector();
    let json = serde_json::to_string(&status)
        .unwrap_or_else(|_| r#"{"available":false,"reason":"probe_failed"}"#.to_string());
    write_to_buf(&json, out_buf, buf_len)
}

/// Candidate invites for a meeting, best first.
///
/// `{"ok":true,"candidates":[{event,overlap_mins,coverage_pct,match_kind}]}`
/// or `{"ok":false,"error":"..."}`. An empty candidate list with `ok:true`
/// means the day was read and nothing lined up — a different thing from a
/// failure, and the host says something different for each.
///
/// # Safety
/// `meeting_dir_ptr` must be a valid NUL-terminated string; `out_buf` must
/// point to at least `buf_len` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_calendar_candidates(
    meeting_dir_ptr: *const c_char,
    out_buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if meeting_dir_ptr.is_null() || out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    let dir_str = match unsafe { CStr::from_ptr(meeting_dir_ptr) }.to_str() {
        Ok(s) if !s.is_empty() => s,
        _ => return -1,
    };
    let dir = std::path::PathBuf::from(dir_str);

    let enabled = state()
        .calendar_context_enabled
        .lock()
        .map(|b| *b)
        .unwrap_or(false);
    if !enabled {
        let json = r#"{"ok":false,"error":"calendar context is off"}"#;
        return write_to_buf(json, out_buf, buf_len);
    }

    let (started, ended) = match meeting_window(&dir) {
        Some(w) => w,
        None => {
            let json = r#"{"ok":false,"error":"meeting has no meta.json yet"}"#;
            return write_to_buf(json, out_buf, buf_len);
        }
    };

    // Ask for the day the recording STARTED, in local time. A call that
    // runs past midnight still finds its invite, because the invite
    // started on the same day the recording did.
    let (day_iso, tz_offset_mins) = crate::calendar::local_day_and_offset(started);
    let now = calendar_now_unix();
    let window = Some((started, ended.unwrap_or(now).max(started)));
    let json = match crate::calendar::fetch_day(&day_iso, tz_offset_mins, window) {
        Ok(events) => {
            let ranked = crate::calendar::rank_for_meeting(started, ended, now, &events);
            let people: usize = ranked.iter().map(|c| c.event.attendees.len()).sum();
            log(&format!(
                "[Calendar] {} event(s) that day, {} candidate(s), {} attendee(s) on them",
                events.len(),
                ranked.len(),
                people
            ));
            // Parked on disk so the answer survives the meeting window
            // being closed — the window's lifecycle is decoupled from the
            // recording, and a lookup living only in its memory is lost
            // the moment it shuts.
            if !ranked.is_empty() {
                let _ = crate::calendar::save_candidates(&dir, &ranked);
            }
            serde_json::json!({ "ok": true, "candidates": ranked }).to_string()
        }
        Err(e) => {
            log(&format!("[Calendar] fetch failed: {}", e));
            crate::telemetry::report(
                crate::telemetry::Subsystem::Integration,
                crate::telemetry::sanitize::error_category(&e.to_string(), None),
                "calendar",
                &e.to_string(),
            );
            serde_json::json!({ "ok": false, "error": format!("{}", e) }).to_string()
        }
    };
    write_to_buf(&json, out_buf, buf_len)
}

/// Candidates parked by an earlier lookup, without going near the CLI.
///
/// This is what lets a reopened meeting window ask the question a closed
/// one could not: `{"ok":true,"candidates":[...]}`, empty when there is
/// nothing pending or the question was already answered. Fast — one small
/// file read — so a host may call it whenever the window appears.
///
/// # Safety
/// `meeting_dir_ptr` must be a valid NUL-terminated string; `out_buf` must
/// point to at least `buf_len` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_calendar_pending(
    meeting_dir_ptr: *const c_char,
    out_buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if meeting_dir_ptr.is_null() || out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    let dir_str = match unsafe { CStr::from_ptr(meeting_dir_ptr) }.to_str() {
        Ok(s) if !s.is_empty() => s,
        _ => return -1,
    };
    let dir = std::path::PathBuf::from(dir_str);
    let answered = crate::calendar::load_assignment(&dir)
        .map(|a| a.answered())
        .unwrap_or(false);
    let candidates = if answered {
        Vec::new()
    } else {
        crate::calendar::load_candidates(&dir)
    };
    let json = serde_json::json!({ "ok": true, "candidates": candidates }).to_string();
    write_to_buf(&json, out_buf, buf_len)
}

/// Record the user's choice for a meeting. `event_json` is one candidate's
/// `event` object; pass NULL or an empty string for "none of these", which
/// is remembered so the picker does not come back on every reopen.
///
/// Returns 1 on success, -1 on a bad argument, -2 if the write failed.
///
/// # Safety
/// Both pointers, when non-NULL, must be valid NUL-terminated strings.
#[no_mangle]
pub unsafe extern "C" fn dimmy_calendar_assign(
    meeting_dir_ptr: *const c_char,
    event_json_ptr: *const c_char,
) -> c_int {
    if meeting_dir_ptr.is_null() {
        return -1;
    }
    let dir_str = match unsafe { CStr::from_ptr(meeting_dir_ptr) }.to_str() {
        Ok(s) if !s.is_empty() => s,
        _ => return -1,
    };
    let dir = std::path::PathBuf::from(dir_str);

    let event = if event_json_ptr.is_null() {
        None
    } else {
        match unsafe { CStr::from_ptr(event_json_ptr) }.to_str() {
            Ok(s) if !s.trim().is_empty() => {
                match serde_json::from_str::<crate::calendar::CalendarEvent>(s) {
                    Ok(e) => Some(e),
                    Err(_) => return -1,
                }
            }
            _ => None,
        }
    };

    match crate::calendar::save_assignment(&dir, event.as_ref()) {
        Ok(()) => {
            // Name the meeting after the invite, but only while it has no
            // name of its own. Without this the calendar knew exactly what
            // the meeting was called and threw it away: today a title only
            // ever comes from the recap's first heading, so a meeting with
            // no recap stayed nameless.
            //
            // The guard is what keeps the existing rule intact. A recap
            // heading is derived from what was actually said and beats
            // "Weekly sync #47", so it must win — and confirming an invite
            // AFTER the recap has run must not overwrite it.
            if let Some(ev) = event.as_ref() {
                let title = ev.title.trim();
                if !title.is_empty() && !crate::meeting::meeting_has_title(&dir) {
                    crate::meeting::update_meeting_meta_title(&dir, title);
                    log("[Calendar] meeting named after the invite");
                }
            }
            log(&format!(
                "[Calendar] meeting assigned: {}",
                if event.is_some() { "event" } else { "none" }
            ));
            1
        }
        Err(e) => {
            log(&format!("[Calendar] assign failed: {}", e));
            -2
        }
    }
}

/// What was decided for this meeting, plus the roster line the recap
/// prompt should carry.
///
/// `{"answered":bool,"dismissed":bool,"event":{...}|null,"roster_line":"..."}`
/// `answered:false` means the user has not been asked yet. Building the
/// roster line HERE rather than in each host is what keeps the wording
/// identical on Windows and macOS.
///
/// # Safety
/// `meeting_dir_ptr` must be a valid NUL-terminated string; `out_buf` must
/// point to at least `buf_len` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn dimmy_calendar_assignment(
    meeting_dir_ptr: *const c_char,
    out_buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    if meeting_dir_ptr.is_null() || out_buf.is_null() || buf_len <= 0 {
        return -1;
    }
    let dir_str = match unsafe { CStr::from_ptr(meeting_dir_ptr) }.to_str() {
        Ok(s) if !s.is_empty() => s,
        _ => return -1,
    };
    let dir = std::path::PathBuf::from(dir_str);

    let json = match crate::calendar::load_assignment(&dir) {
        Some(a) => {
            let roster = a
                .event
                .as_ref()
                .map(crate::calendar::roster_for_prompt)
                .unwrap_or_default();
            serde_json::json!({
                "answered": a.answered(),
                "dismissed": a.dismissed,
                "event": a.event,
                "roster_line": roster,
            })
            .to_string()
        }
        None => r#"{"answered":false,"dismissed":false,"event":null,"roster_line":""}"#.to_string(),
    };
    write_to_buf(&json, out_buf, buf_len)
}

/// Open an interactive `claude` session on `/mcp` so the user can
/// authorise the calendar connector. Returns 1 on spawn, -1 otherwise.
///
/// Dimmy cannot perform the authorisation itself — the handshake needs a
/// terminal the user answers, and the CLI keeps a credential store that
/// authorising on claude.ai does not reach.
#[no_mangle]
pub extern "C" fn dimmy_calendar_spawn_setup() -> c_int {
    match crate::calendar::spawn_connector_setup() {
        Ok(()) => 1,
        Err(e) => {
            log(&format!("[Calendar] setup spawn failed: {}", e));
            -1
        }
    }
}

#[cfg(test)]
mod stop_drain_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn a_press_waits_for_the_stop_that_is_still_reading_the_audio() {
        let flag = Arc::new(AtomicBool::new(true));
        let stop = Arc::clone(&flag);
        let drain = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            stop.store(false, Ordering::SeqCst);
        });
        assert!(stop_drain_settled(&flag, Duration::from_secs(5)));
        assert!(
            !flag.load(Ordering::SeqCst),
            "returned before the drain ended"
        );
        drain.join().expect("drain");
    }

    #[test]
    fn a_stop_that_never_finishes_refuses_the_press_instead_of_losing_its_audio() {
        let flag = AtomicBool::new(true);
        assert!(!stop_drain_settled(&flag, Duration::from_millis(20)));
    }
}

#[cfg(test)]
mod license_refresh_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    static LICENSE_FILE: Mutex<()> = Mutex::new(());

    fn serve_once(status_line: &'static str, body: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().expect("accept");
            let mut req = Vec::new();
            let mut chunk = [0u8; 4096];
            while let Ok(n) = s.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                req.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&req);
                if let Some(h) = text.find("\r\n\r\n") {
                    let len = text[..h]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    if req.len() >= h + 4 + len {
                        break;
                    }
                }
            }
            let resp = format!(
                "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                status_line,
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes());
        });
        format!("http://{}", addr)
    }

    fn with_token<F: FnOnce()>(f: F) {
        let _g = LICENSE_FILE.lock().unwrap_or_else(|p| p.into_inner());
        license::save_license_file("h.p.s").expect("save");
        f();
        let _ = license::forget_license();
    }

    #[test]
    fn a_definitive_rejection_removes_the_token_and_leaves_the_free_state() {
        for (status, body) in [
            ("403 Forbidden", r#"{"error":"license_revoked"}"#),
            ("403 Forbidden", r#"{"error":"license_withdrawn"}"#),
            ("403 Forbidden", r#"{"error":"license_deleted"}"#),
            ("404 Not Found", r#"{"error":"license_not_found"}"#),
            ("403 Forbidden", r#"{"error":"device_deactivated"}"#),
            ("404 Not Found", r#"{"error":"device_not_found"}"#),
        ] {
            with_token(|| {
                let out = refresh_license_at(&serve_once(status, body));
                assert_eq!(out["revoked"], true, "{status} {body}: {out}");
                assert!(
                    matches!(license::load_license_file(), Ok(None)),
                    "{body}: token still on disk"
                );
            });
        }
    }

    #[test]
    fn a_server_error_or_a_dead_network_keeps_the_token() {
        with_token(|| {
            for (status, body) in [
                (
                    "503 Service Unavailable",
                    r#"{"error":"license_not_found"}"#,
                ),
                ("409 Conflict", r#"{"error":"license_expired"}"#),
                ("401 Unauthorized", r#"{"error":"token_expired"}"#),
                ("429 Too Many Requests", r#"{"error":"rate_limited"}"#),
            ] {
                let out = refresh_license_at(&serve_once(status, body));
                assert_eq!(out["ok"], false);
                assert!(out.get("revoked").is_none(), "{status}: {out}");
            }
            assert_eq!(
                license::load_license_file().ok().flatten().as_deref(),
                Some("h.p.s")
            );
        });
        with_token(|| {
            let port = TcpListener::bind("127.0.0.1:0")
                .expect("bind")
                .local_addr()
                .expect("addr")
                .port();
            let out = refresh_license_at(&format!("http://127.0.0.1:{}", port));
            assert_eq!(out["ok"], false);
            assert_eq!(
                license::load_license_file().ok().flatten().as_deref(),
                Some("h.p.s")
            );
        });
    }
}
