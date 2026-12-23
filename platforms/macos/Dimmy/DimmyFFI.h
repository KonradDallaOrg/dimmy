//
//  DimmyFFI.h
//  Dimmy
//
//  C bridging header for the Rust FFI layer (ffi.rs).
//  All functions are defined in libdimmy_lib.a.
//

#ifndef DimmyFFI_h
#define DimmyFFI_h

#include <stdint.h>

// ── Lifecycle ───────────────────────────────────────────────────────

/// Initialize the Dimmy core. Must be called once before any other function.
/// Returns 0 on success, -1 on error.
int32_t dimmy_init(void);

/// Shut down: stop audio, save config and clean up.
void dimmy_shutdown(void);

/// Register event callback. The native UI provides a function pointer that
/// receives JSON strings for events (recording_progress, chunk_status, etc.).
void dimmy_set_event_callback(void (*_Nonnull cb)(const char * _Nonnull));

// ── Recording ───────────────────────────────────────────────────────

/// Start recording. Returns 0=OK, -1=no API key, -2=already recording.
int32_t dimmy_start_recording(void);

/// Stop recording and get transcript. Returns transcript length, or negative on error.
/// Transcript is written to out_buf (null-terminated).
int32_t dimmy_stop_recording(char * _Nonnull out_buf, int32_t buf_len);

/// Cancel recording without transcribing.
void dimmy_cancel_recording(void);

// ── Config ──────────────────────────────────────────────────────────

/// Get full config as JSON string. Returns length written, or -1 on error.
int32_t dimmy_get_config_json(char * _Nonnull out_buf, int32_t buf_len);

/// Set config from JSON string. Returns 0=OK, -1=error.
int32_t dimmy_set_config_json(const char * _Nonnull json_ptr);

// ── Audio ───────────────────────────────────────────────────────────

/// Get current microphone amplitude (0.0 - 1.0).
float dimmy_get_amplitude(void);

/// Peak amplitude of the secondary (loopback / system audio) buffer.
/// 0.0 when no Mix-mode meeting is active or the buffer is empty.
/// Used by the meeting-window dual-band waveform to render mic + system
/// as two stacked bands so the user sees both streams at a glance.
float dimmy_get_loopback_amplitude(void);

/// Get device list as JSON array. Returns length written, or -1 on error.
int32_t dimmy_list_devices_json(char * _Nonnull out_buf, int32_t buf_len);

/// Check audio device health. Returns JSON with diagnostic info.
int32_t dimmy_check_audio_health(char * _Nonnull out_buf, int32_t buf_len);

// ── LLM ─────────────────────────────────────────────────────────────

/// Cycle LLM style. direction: +1 = next, -1 = previous.
void dimmy_cycle_llm_style(int32_t direction);

/// Cycle LLM tone. direction: +1 = next, -1 = previous.
void dimmy_cycle_llm_tone(int32_t direction);

/// Process text through LLM enhancement. Returns length written to buffer,
/// or -1 on error, 0 if LLM disabled/style=Off.
int32_t dimmy_process_with_llm(const char * _Nonnull text_ptr,
                               char * _Nonnull out_buf,
                               int32_t buf_len);

/// Command Mode: transform (or replace) the user's selected text using
/// their spoken instruction. Returns bytes written (>0) on success, or
/// -1 invalid input, -2 dispatch failed, -3 no LLM key, -4 local model
/// missing, -5 runtime create failed.
int32_t dimmy_command_transform(const char * _Nonnull selection_ptr,
                                const char * _Nonnull spoken_ptr,
                                char * _Nonnull out_buf,
                                int32_t buf_len);

// ── Stats ───────────────────────────────────────────────────────────

/// Update cumulative stats. Returns 0=OK, -1=invalid input.
int32_t dimmy_update_stats(int32_t words, double speaking_secs);

// ── Utility ─────────────────────────────────────────────────────────

/// Check if an API key is configured. Returns 1=yes, 0=no.
int32_t dimmy_has_api_key(void);

/// Check if recording is active. Returns 1=yes, 0=no.
int32_t dimmy_is_recording(void);

// ── Local STT ──────────────────────────────────────────────────────

/// Get JSON array of available local models with download status.
/// Returns bytes written, or -1 on error.
int32_t dimmy_list_local_models(char * _Nonnull out_buf, int32_t buf_len);

/// Download a model file. BLOCKING — call from a background thread.
/// Emits "model_download_progress" events via the event callback.
/// Returns 0 on success, -1 on error.
int32_t dimmy_download_model(const char * _Nonnull filename);

/// Check if a specific model file exists locally.
/// Returns 1=yes, 0=no.
int32_t dimmy_model_exists(const char * _Nonnull filename);

/// Directory of the LIVE meeting, empty when none is recording. Lets a
/// window opened mid-recording read the transcript written so far off
/// disk instead of starting blank. Returns bytes written, 0 when no
/// meeting is live.
int32_t dimmy_meeting_active_dir(char * _Nonnull out_buf, int32_t buf_len);

// ── Qwen3-ASR (third local STT backend, via llama.cpp mtmd) ─────────

/// JSON array of the Qwen3-ASR variants with per-entry download status.
/// One entry is TWO files (model + audio projector) and `size_mb` covers
/// the pair, so `downloaded` means both halves are present.
int32_t dimmy_qwen_asr_models_json(char * _Nonnull out_buf, int32_t buf_len);

/// 1 = both halves of the named variant are on disk, 0 otherwise. Takes
/// the TEXT model filename; the projector is derived from it.
int32_t dimmy_qwen_asr_bundle_present(const char * _Nonnull model_file);

/// Download both halves. BLOCKING — call from a background thread. Emits
/// "qwen_asr_download_progress" with {filename,downloaded,total}, where the
/// numbers cover the pair. Returns 0=OK, -1=error.
int32_t dimmy_qwen_asr_download(const char * _Nonnull model_file);

// ── Whistle (CPU-only local STT backend) ─────────────────────────────

/// 1 = model and engine on disk, 0 = not downloaded, -1 = no engine for
/// this platform (hide the entry).
int32_t dimmy_whistle_status(void);

/// Size of the download (model + engine) in MB.
int32_t dimmy_whistle_size_mb(void);

/// Download model and engine. BLOCKING — call from a background thread.
/// Emits "whistle_download_progress" with {downloaded,total}.
/// Returns 0=OK, -1=error.
int32_t dimmy_whistle_download(void);

// ── Nemotron (streaming local STT backend, runs on the GPU) ──────────

/// 1 = model on disk, 0 = not downloaded, -1 = not available on this
/// platform (hide the entry).
int32_t dimmy_nemotron_status(void);

/// Size of the download in MB.
int32_t dimmy_nemotron_size_mb(void);
int32_t dimmy_nemotron_full_status(void);
int32_t dimmy_nemotron_full_size_mb(void);
int32_t dimmy_nemotron_full_download(void);
int32_t dimmy_nemotron_restart_needed(void);

/// Download the model. BLOCKING — call from a background thread.
/// Emits "nemotron_download_progress" with {downloaded,total}.
/// Returns 0=OK, -1=error.
int32_t dimmy_nemotron_download(void);

// ── Download center (one queue for every on-device model) ───────────

/// Queue a download of the On-device row `id` (whisper .bin, LLM .gguf,
/// "parakeet:fp32", "qwen:<file>"). Non-blocking; state arrives as
/// "model_download" events {id,state,done,total,error?}.
/// Returns 0=queued, 1=already queued/downloading, -1=unknown id.
int32_t dimmy_model_download_enqueue(const char * _Nonnull id);

/// Cancel a queued or running download (the partial file stays for a
/// resume). Returns 0=cancelled, -1=nothing to cancel.
int32_t dimmy_model_download_cancel(const char * _Nonnull id);

/// Delete an On-device model from disk, partial download included.
/// BLOCKING (drops a loaded copy first): call off the main thread.
/// Returns 0=removed, 1=nothing on disk, 2=queued/downloading,
/// -1=unknown id, -2=could not remove (in use), -3=not deletable from Dimmy.
int32_t dimmy_model_delete(const char * _Nonnull id);

/// JSON array of every job, same shape as the event payload. Returns
/// bytes written or -1.
int32_t dimmy_model_download_snapshot_json(char * _Nonnull out_buf, int32_t buf_len);

// ── Parakeet TDT v3 FP32 (alternative local STT backend) ────────────

/// 1 = the Parakeet FP32 bundle (~2.5 GB) is fully on disk, 0 otherwise.
int32_t dimmy_parakeet_bundle_present(void);

/// Download the Parakeet bundle into the dimmy config dir. BLOCKING —
/// call from a background thread. Emits "parakeet_bundle_download_progress"
/// events with {downloaded,total}. Returns 0=OK, -1=error.
int32_t dimmy_parakeet_download_bundle(void);

// ── Speaker diarization (Nemotron-3-Diarization) ─────────────────

/// 1 when the diarization model (both graphs) is on disk, 0 otherwise.
int32_t dimmy_diarization_model_present(void);

/// Download the diarization model (~104 MB). BLOCKING — call from a
/// background thread. Emits "diarization_download_progress" events with
/// {downloaded,total}. Returns 0=ready, -1=failed.
int32_t dimmy_diarization_download(void);

/// Rename a diarized speaker: rewrites speakers.json AND the labels in
/// transcripts.txt. rc: 0 ok, -1 bad args, -2 unknown id, -3 io,
/// -4 invalid name, -5 duplicate name.
int32_t dimmy_meeting_rename_speaker(const char * _Nonnull dir,
                                     const char * _Nonnull id,
                                     const char * _Nonnull name);

/// Direct PCM → text via Parakeet (used by tests / smoke; the live STT
/// path goes through dimmy_stop_recording()). Returns bytes written, or -1.
int32_t dimmy_parakeet_transcribe(const float * _Nullable pcm_ptr,
                                  int32_t pcm_len,
                                  char * _Nonnull out_buf,
                                  int32_t buf_len);

/// Pre-load the Parakeet sessions + run a tiny dummy inference so the
/// user's first real recording skips the ~6 s cold path. BLOCKING —
/// call from a background thread. Returns 0 on success, -1 on error
/// (most commonly "bundle not present" — caller should guard).
int32_t dimmy_parakeet_warmup(void);

// ── Local LLM ────────────────────────────────────────────────────────

/// Get JSON array of available local LLM models with download status.
int32_t dimmy_list_llm_models(char * _Nonnull out_buf, int32_t buf_len);

/// Download an LLM model file. BLOCKING — call from background thread.
int32_t dimmy_download_llm_model(const char * _Nonnull filename);

/// Check if a specific LLM model file exists locally. Returns 1=yes, 0=no.
int32_t dimmy_llm_model_exists(const char * _Nonnull filename);

// ── Transcription History ──────────────────────────────────────────

/// Save a transcript to history. Returns transcript ID, or -1 on error.
int32_t dimmy_history_save(const char * _Nonnull text,
                           const char * _Nullable language,
                           double duration);

/// Get recent transcripts as JSON array. Returns bytes written, or -1 on error.
int32_t dimmy_history_recent(int32_t limit,
                             char * _Nonnull out_buf,
                             int32_t buf_len);

/// Search transcripts via full-text search. Returns bytes written, or -1 on error.
int32_t dimmy_history_search(const char * _Nonnull query,
                             int32_t limit,
                             char * _Nonnull out_buf,
                             int32_t buf_len);

/// Delete a transcript by ID. Returns 0=OK, -1=error.
int32_t dimmy_history_delete(int32_t id);

/// Get history stats as JSON. Returns bytes written, or -1 on error.
int32_t dimmy_history_stats(char * _Nonnull out_buf, int32_t buf_len);

// ── Telemetry ──────────────────────────────────────────────────────

/// Submit user feedback through the telemetry pipeline. Best-effort:
/// returns 0 on success (queued) or empty input, -1 on precondition error.
/// Empty messages are silent no-ops.
int32_t dimmy_telemetry_capture_feedback(const char * _Nullable kind,
                                         const char * _Nullable message,
                                         const char * _Nullable email);

/// 1 = analytics on, 0 = off. Reflects the user toggle (PostHog).
int32_t dimmy_telemetry_is_enabled(void);
int32_t dimmy_telemetry_set_enabled(int32_t enabled);

/// 1 = crash reporting on, 0 = off. Reflects the user toggle (Sentry).
int32_t dimmy_telemetry_is_crash_enabled(void);
int32_t dimmy_telemetry_set_crash_enabled(int32_t enabled);

/// 1 exactly once per native crash from the previous launch that waits for
/// the user's answer (crash reports off): show the dialog now. 0 = nothing.
int32_t dimmy_crash_report_prompt(void);

/// The answer: send 1 = send that one report, 0 = delete it.
/// Returns 1 sent, 0 deleted, -1 nothing pending.
int32_t dimmy_crash_report_resolve(int32_t send);

/// Localized dialog words. kind: title | body | send | dont_send | always.
int32_t dimmy_crash_report_text(const char * _Nonnull kind, const char * _Nonnull lang,
                                char * _Nonnull out_buf, int32_t buf_len);

/// Anonymous distinct_id used by PostHog. Returns bytes written, or -1.
int32_t dimmy_telemetry_anonymous_id(char * _Nonnull out_buf, int32_t buf_len);

/// Wipe + regenerate the anonymous_id (used by "Reset analytics ID").
int32_t dimmy_telemetry_reset_anonymous_id(void);

/// Full telemetry status as JSON. Returns bytes written, or -1.
int32_t dimmy_telemetry_status(char * _Nonnull out_buf, int32_t buf_len);

/// Send a host exception to Sentry (crash-report consent only). NEVER pass
/// the exception reason: it can carry paths and user text. `frames` is one
/// `function\tfile\tline` per line, innermost first, and may be NULL.
/// `fatal` = 1 blocks up to 2 s so the event leaves before the process dies.
/// Returns 1 sent, -1 bad input, -2 no consent, -3 no DSN.
int32_t dimmy_telemetry_capture_host_exception(const char * _Nonnull host,
                                               const char * _Nonnull source,
                                               const char * _Nonnull exception_type,
                                               const char * _Nullable frames,
                                               int32_t fatal);

/// Call once ON the main thread at launch: the thread whose stack
/// `dimmy_telemetry_capture_ui_hang` reports.
void dimmy_telemetry_register_ui_thread(void);

/// The main thread has not answered for 5 s: report its stack to Sentry
/// (crash-report consent only). Same return codes as above.
int32_t dimmy_telemetry_capture_ui_hang(const char * _Nonnull host);

// ── Autostart ──────────────────────────────────────────────────────

int32_t dimmy_autostart_is_enabled(void);
int32_t dimmy_autostart_set_enabled(int32_t enabled);

// ── Diagnostics / GPU ──────────────────────────────────────────────

/// Probe default input device + record a few ms of audio to flag issues.
/// Returns bytes written to a JSON status report, or -1 on error.
int32_t dimmy_check_audio_health(char * _Nonnull out_buf, int32_t buf_len);

/// Build version (CARGO_PKG_VERSION). Returns bytes written, or -1.
int32_t dimmy_get_version(char * _Nonnull out_buf, int32_t buf_len);

/// Build flavor — "" (prod) or "staging". Embedded at compile time
/// via DIMMY_BUILD_FLAVOR. UIs surface a "STAGING" watermark on
/// non-prod flavors. Returns bytes written, or -1 on null buffer.
int32_t dimmy_build_flavor(char * _Nonnull out_buf, int32_t buf_len);

/// Config-dir name as embedded at build time via DIMMY_CONFIG_NAMESPACE
/// (default "dimmy"). DECOUPLED from build flavor since 2026-05-16 — a
/// flavor=staging build that ships under the prod packId keeps the prod
/// config dir. Native UIs MUST use this to locate config.json / meetings
/// / history; deriving the dir from the flavor is the 2026-05-16
/// onboarding-restart bug. Returns bytes written, or -1.
int32_t dimmy_config_dir_name(char * _Nonnull out_buf, int32_t buf_len);

/// Effective meetings directory — honours the user's `meeting_storage_path`
/// override (with a writability fallback to the default
/// `<configdir>/meetings`). Resolve fresh on each call; the user can change
/// it at runtime. Returns bytes written, or -1.
int32_t dimmy_meetings_dir(char * _Nonnull out_buf, int32_t buf_len);

/// Embedded model catalog as a JSON string (single source of truth for the
/// cloud models offered per provider). Returns the TOTAL byte length of the
/// catalog JSON, always — pass out_buf=NULL to query the length, and if the
/// return value is >= buf_len the content was truncated (allocate return+1
/// and call again).
int32_t dimmy_model_catalog_json(char * _Nullable out_buf, int32_t buf_len);

/// GNU AGPL v3 text and the third-party licence notices, compiled into the
/// core. Same length-query contract as dimmy_model_catalog_json: returns the
/// TOTAL byte length, pass out_buf=NULL to size, then call again.
int32_t dimmy_license_text(char * _Nullable out_buf, int32_t buf_len);
int32_t dimmy_third_party_notices(char * _Nullable out_buf, int32_t buf_len);
// kind 0 licence | 1 open source notices: JSON blocks, same length-query
// contract as dimmy_license_text. -1 for an unknown kind.
int32_t dimmy_legal_document(int32_t kind, char * _Nullable out_buf, int32_t buf_len);

/// Terms of Service / EULA version the user is asked to accept. Store it in
/// the `terms_accepted_version` config field on acceptance. Bytes written, -1
/// on a null buffer.
int32_t dimmy_terms_version(char * _Nonnull out_buf, int32_t buf_len);

/// Recording-consent notice text (shared across platforms). `kind` is
/// "modal" (pre-record confirmation shown to the recorder) or "announcement"
/// (spoken via TTS + pasted in the call chat for the participants; the
/// announcement discloses local vs cloud processing based on current config).
/// `lang` is a BCP-47-ish tag (e.g. "en", "it-IT"); unsupported tags fall back
/// to English. Returns bytes written, or -1 on null buffer / bad kind.
int32_t dimmy_consent_text(const char * _Nonnull kind, const char * _Nonnull lang,
                           char * _Nonnull out_buf, int32_t buf_len);

/// The participant announcement for THIS meeting. Picks one of the wordings
/// so the notice does not repeat itself verbatim every day, writes the chosen
/// index to `out_variant`, and returns the text to paste into the chat. Pass
/// that same index to dimmy_consent_audio: the spoken take and the pasted
/// text are the same notice and may never disagree. Returns bytes written,
/// or -1 on bad args.
int32_t dimmy_consent_announcement(const char * _Nonnull lang,
                                   int32_t * _Nonnull out_variant,
                                   char * _Nonnull out_buf, int32_t buf_len);

/// The recorded take for `variant`, as MP3 bytes compiled into the library.
/// The pointer is static read-only data: do NOT free it, it stays valid for
/// the process lifetime. Writes the length to `out_len`. Returns NULL on bad
/// args.
const uint8_t * _Nullable dimmy_consent_audio(const char * _Nonnull lang,
                                              int32_t variant,
                                              int32_t * _Nonnull out_len);

/// 1 when the tester marker file mute-consent-audio is in the config dir on a staging /
/// rc build: the host plays nothing, not even the system voice. 0 otherwise.
int32_t dimmy_consent_audio_muted(void);

/// Which language is SPOKEN in an audio file, as its English name ("Italian")
/// ready to drop into a prompt. Writes 0 bytes when it cannot be established
/// — no detection model on disk, unreadable or short audio, or sampled
/// windows that disagree — and callers then keep the wording they already
/// use. Advisory: nothing may depend on it succeeding. Costs ~1.4 s.
/// Returns bytes written (0 = undecided), or -1 on bad arguments.
int32_t dimmy_detect_audio_language(const char * _Nonnull path,
                                    char * _Nonnull out_buf, int32_t buf_len);

/// Localized EU AI Act art. 50(5) notice shown above a recap. `kind` is
/// "title" or "hint"; `lang` is a BCP-47-ish tag falling back to English.
/// Returns bytes written, or -1 on null args / unknown kind. Kept separate
/// from dimmy_consent_text on purpose: different obligation, different
/// audience.
int32_t dimmy_ai_notice_text(const char * _Nonnull kind, const char * _Nonnull lang,
                             char * _Nonnull out_buf, int32_t buf_len);

/// Append a consent event to the local append-only audit log
/// (<configdir>/consent.jsonl). `kind` is the event tag the host emits:
/// "confirmed", "declined", "notice_played_locally", "notice_copied",
/// "auto_start_confirmed". Returns 0, or -1.
int32_t dimmy_consent_log_event(const char * _Nonnull kind, const char * _Nullable lang);

/// Track that a meeting recording was started/stopped from a shortcut or menu.
/// `source` is mapped to a fixed categorical tag (hotkey|menu|jumplist|other)
/// inside the core before emitting — never forwarded verbatim.
void dimmy_track_meeting_action(const char * _Nullable source);

/// GPU known-bad marker status as JSON. Returns bytes written, or -1.
int32_t dimmy_gpu_get_status(char * _Nonnull out_buf, int32_t buf_len);
// Best-effort GPU description for onboarding + Diagnostics. See
// core/src/hardware.rs — fitness answers whether models FIT, not how fast.
int32_t dimmy_hardware_json(char * _Nonnull out_buf, int32_t buf_len);

/// Clear the known-bad GPU marker so we re-probe Metal next launch.
int32_t dimmy_gpu_clear_known_bad(void);

// ── Licensing ──────────────────────────────────────────────────────

// dimmy_license_set_server_url removed from the public ABI. The Rust
// implementation is now gated behind cfg(debug_assertions) and the
// Mac Settings UI that called it has been deleted. Release dylibs
// embed the URL via DIMMY_LICENSE_SERVER_URL at compile time.

/// Current license status as JSON. Schema:
///   { kind, tier?, days_remaining?, days_offline?, error?,
///     cloud_enabled, updates_enabled, scopes: [...] }
int32_t dimmy_license_status_json(char * _Nonnull out_buf, int32_t buf_len);

/// POST /api/trial/start { email }. Writes JSON {ok, magic_link?, error?}.
int32_t dimmy_license_request_trial(const char * _Nonnull email,
                                    char * _Nonnull out_buf,
                                    int32_t buf_len);

/// GET /api/activate?code=...&device_label=... — on success persists the
/// returned token to ~/.config/dimmy/license.json.
int32_t dimmy_license_redeem(const char * _Nonnull code,
                             const char * _Nullable device_label,
                             char * _Nonnull out_buf,
                             int32_t buf_len);

/// POST /api/refresh — bumps last_seen + rotates token.
int32_t dimmy_license_refresh(char * _Nonnull out_buf, int32_t buf_len);

/// Delete the on-disk license file. Useful for "Sign out". Returns 0=ok.
int32_t dimmy_license_clear(void);

/// Capability check: 1=scope present, 0=denied, -1=null input.
int32_t dimmy_license_has_scope(const char * _Nonnull scope_name);

/// POST /api/devices/list — JSON {ok, license_id, tier, max_devices, devices: [...]}.
int32_t dimmy_license_devices_list(char * _Nonnull out_buf, int32_t buf_len);

/// POST /api/devices/deactivate { device_id? }. Pass NULL to self-sign-out.
int32_t dimmy_license_device_deactivate(const char * _Nullable device_id,
                                        char * _Nonnull out_buf,
                                        int32_t buf_len);

/// POST /api/checkout/create — returns Stripe Checkout URL (or 409
/// with current_tier when the email already has an active license).
/// `tier` must be "monthly" | "annual" | "lifetime".
/// `email` is optional (NULL = anonymous / token-authenticated path).
int32_t dimmy_license_checkout_url(const char * _Nonnull tier,
                                   const char * _Nullable email,
                                   char * _Nonnull out_buf,
                                   int32_t buf_len);

/// POST /api/billing-portal — returns Stripe Customer Portal URL.
/// Only valid for paid licenses.
int32_t dimmy_license_billing_portal_url(char * _Nonnull out_buf, int32_t buf_len);

/// GET /api/config — writes {ok, sales_open}. Closed shows "I'd buy this".
int32_t dimmy_license_sales_open(char * _Nonnull out_buf, int32_t buf_len);

/// POST /api/lead (source app_interest) — "I'd buy this" while sales are
/// closed. `contact_consent` is the dialog's checkbox (1 = ticked); the
/// server refuses the lead without it. Writes {ok, error?}.
int32_t dimmy_license_register_interest(const char * _Nonnull tier,
                                        const char * _Nonnull email,
                                        int32_t contact_consent,
                                        char * _Nonnull out_buf,
                                        int32_t buf_len);

/// POST /api/plan-change — switch monthly⇄annual via Stripe subscription
/// update API (proration handled server-side). Reject path: lifetime tier
/// or first-purchase. After success, callers should call dimmy_license_refresh
/// to pick up the new tier in the local token.
int32_t dimmy_license_plan_change(const char * _Nonnull new_tier,
                                  char * _Nonnull out_buf,
                                  int32_t buf_len);

// ── App context (foreground-app rules) ───────────────────────────

/// Push the foreground-app snapshot captured at hotkey-down. JSON shape:
///   {"process_name":"","bundle_id":"com.tinyspeck.slackmacgap","wm_class":""}
/// Returns 0 on success, non-zero on parse error.
int32_t dimmy_set_app_context(const char * _Nullable json_ptr);

/// Clear the foreground-app snapshot. Call after transcription completes
/// so a stale snapshot can't bleed into the next recording.
void dimmy_clear_app_context(void);

// ── Audio file load ──────────────────────────────────────────────

/// Synchronously transcribe a WAV file via the active local STT
/// backend. Returns transcript length on success, negative on error.
/// Emits `file_transcribe_progress` events between chunks. Cloud mode
/// is unsupported via this entry point (returns -4).
int32_t dimmy_transcribe_file(const char * _Nonnull path_ptr,
                              char * _Nonnull out_buf,
                              int32_t buf_len);

/// Re-transcribe a meeting's per-track audio (audio_mic + audio_system) in
/// chunks, rebuilding transcripts.txt with `[<ms> ms] [band] text` lines
/// (speaker turns + timestamps) and returning the merged transcript. Honors
/// the active backend (cloud / parakeet / whisper). rc: bytes on success,
/// -1 bad args, -2 no audio, -3 write failed, -5 empty, -6 cloud config.
int32_t dimmy_meeting_retranscribe(const char * _Nonnull dir_ptr,
                                   char * _Nonnull out_buf,
                                   int32_t buf_len);

// ── Meeting mode ─────────────────────────────────────────────────

/// Start a meeting recording. Returns the session id length on success;
/// -1 already-active or unable to lock; -3 audio/session start failure.
int32_t dimmy_meeting_start(char * _Nonnull out_buf, int32_t buf_len);

/// Push externally-captured system-audio samples (macOS ScreenCaptureKit path).
/// Forwards to audio_buffer_secondary and aec_ref_ring in the Rust worker.
/// Returns 0 on success, -1 on error.
int32_t dimmy_push_loopback_audio(const float * _Nonnull samples, int32_t count, int32_t sample_rate);

/// Sample rate (Hz) the cpal mic stream is currently running at, or 0
/// when no recording is in flight. Used by SystemAudioCaptureService
/// to match SCStream's rate to the mic's native rate (avoids macOS
/// audio HAL renegotiation during meetings).
int32_t dimmy_get_active_mic_sample_rate(void);

/// Device-native sample rate of the cpal mic (Hz), or 0 when no recording
/// is in flight. Use this in preference to `dimmy_get_active_mic_sample_rate`
/// when sizing an external loopback path (e.g. SCStream) so the wire rate
/// matches the mic's actual rate — not the canonical post-resample 48 kHz.
int32_t dimmy_get_active_mic_device_rate(void);

/// Probed sample rate cpal would open the configured mic at (no stream
/// opened). Use this when `dimmy_get_active_mic_sample_rate` returns 0
/// because cpal hasn't started yet — typical for macOS SCStream config
/// that runs concurrently with the first dimmy_meeting_start.
int32_t dimmy_probe_primary_sample_rate(void);

/// Tell the Rust core which rate the next dimmy_push_loopback_audio
/// stream will run at. Called by SystemAudioCaptureService BEFORE
/// dimmy_meeting_start so audio_system.wav is opened with the correct
/// header. Pass 0 to clear. Returns 0 on success, -1 on out-of-range.
int32_t dimmy_set_loopback_sample_rate(int32_t rate);

/// Stop the active meeting. Returns JSON with id/dir/transcript/
/// duration_secs/chunk_count/error. Negative on error / no active session.
int32_t dimmy_meeting_stop(char * _Nonnull out_buf, int32_t buf_len);

/// Persist the LLM-produced recap + actions (+ optional translation) into
/// the meeting directory. Pass nulls/empty to skip a field. 0 ok, -1 error.
/// `model_ptr` names the model that wrote the recap and is recorded in the
/// machine-readable AI-generated marker; pass null when it is unknown (a
/// wrong attribution is worse than none). The core strips a `cloud:` /
/// `local:` picker prefix, so pass the override value verbatim.
int32_t dimmy_meeting_save_post_process(const char * _Nonnull dir_ptr,
                                        const char * _Nullable recap_ptr,
                                        const char * _Nullable actions_ptr,
                                        const char * _Nullable translated_ptr,
                                        const char * _Nullable model_ptr);

/// JSON array of orphaned meeting directories (`.recording` marker still
/// present from a crashed session). UI can offer "recover meeting?".
int32_t dimmy_meeting_list_orphans(char * _Nonnull out_buf, int32_t buf_len);

/// Mark the meetings a crash left behind as interrupted, once; JSON array of
/// {id, dir, transcript_size_bytes}. Called at launch.
int32_t dimmy_meeting_recover_interrupted(char * _Nonnull out_buf, int32_t buf_len);

/// Set a meeting's title through the core's atomic meta.json writer.
/// 0 = ok, -1 = bad argument.
int32_t dimmy_meeting_set_title(const char * _Nonnull dir_ptr, const char * _Nonnull title_ptr);

/// A meeting from an already-transcribed audio file: the core makes the
/// folder, transcript, audio copy and meta.json. Writes the folder path;
/// returns its length, -1 bad argument, -2 not written.
int32_t dimmy_meeting_import(const char * _Nullable source_ptr,
                             const char * _Nonnull transcript_ptr,
                             double duration_secs,
                             char * _Nonnull out_buf, int32_t buf_len);

/// Record a recap running (status 0) or failed (1, with a reason) in
/// meta.json. 0 = ok, -1 = bad argument.
int32_t dimmy_meeting_set_recap_status(const char * _Nonnull dir_ptr, int32_t status,
                                       const char * _Nullable reason_ptr);

/// 1 when the consent audit log holds an event of this kind, 0 not, -1 bad arg.
int32_t dimmy_consent_has(const char * _Nonnull kind_ptr);

/// The core's onboarding marker: 1 done, 0 not.
int32_t dimmy_onboarding_done(void);

/// Mark onboarding done (1) or not (0). 0 = ok, -1 = failed.
int32_t dimmy_onboarding_set_done(int32_t done);

/// 1 = a meeting is currently active, 0 otherwise. Used to gate the
/// dictation hotkey while a meeting is recording (cpal collision).
int32_t dimmy_meeting_is_active(void);

/// Pause the active meeting. While paused the worker keeps cpal capturing
/// (we don't bounce the streams — that races with device acquisition on
/// resume) but skips WAV writes + STT chunks. On resume, the worker
/// advances its cursors past the gap so the paused window is excluded
/// from `audio.wav` and from the chunked transcript timeline; a
/// `[paused N ms]` line lands in `transcripts.txt` at the seam.
///
/// Return-code contract:
///   1  → state actually flipped (was running, now paused)
///   0  → no-op (already paused, or no meeting active)
///  -1  → internal lock failure (rare)
int32_t dimmy_meeting_pause(void);

/// Resume a paused meeting. Idempotent: same return-code contract as
/// `dimmy_meeting_pause` (1 flipped, 0 no-op, -1 lock failure).
int32_t dimmy_meeting_resume(void);

/// 1 if the active meeting is currently paused, 0 otherwise (including
/// no meeting active). Used to render the Pause/Resume button correctly
/// when re-attaching to an in-flight meeting (e.g. window reopened
/// while a meeting started from the pill is still running).
int32_t dimmy_meeting_is_paused(void);

// ── Recap LLM provider key (multi-vendor keystore) ───────────────

/// Save an API key for a specific provider into the chosen keystore
/// scope, WITHOUT changing `llm_api_url`. Pass `scope_ptr="llm"` for
/// the LLM-scope (cross-vendor recap that reuses LLM scope) or
/// `scope_ptr="recap"` for the dedicated Recap-scope (toggle "Use my
/// saved <Vendor> key" OFF). Empty `key_ptr` clears the stored key
/// for that (scope, provider) pair.
/// Returns: 0 saved/cleared, -1 invalid arg, -2 keystore write failed.
int32_t dimmy_save_llm_provider_key(const char * _Nonnull scope_ptr,
                                    const char * _Nonnull provider_ptr,
                                    const char * _Nonnull key_ptr);

// ── Notion integration ────────────────────────────────────────────

/// Save the user's Notion integration token to the AES-256 keystore.
/// Empty string clears it. Returns 0 on success, -1 on failure.
int32_t dimmy_notion_set_token(const char * _Nonnull token_ptr);

/// Returns 1 if a Notion token is currently stored, 0 otherwise.
int32_t dimmy_notion_has_token(void);

/// Verify the stored token by pinging /v1/users/me. Writes JSON
/// `{"ok":true,"bot_name":"...","workspace_name":"..."}` or
/// `{"ok":false,"error":"..."}` to out_buf. Returns the JSON length,
/// or -1 on invalid args.
int32_t dimmy_notion_test_connection(char * _Nonnull out_buf, int32_t buf_len);

/// Search Notion for accessible pages + databases. Writes a JSON
/// array of `{id,object,title,parent_label,url}` to out_buf.
/// Returns the JSON length, -1 on invalid args.
int32_t dimmy_notion_search(const char * _Nonnull query_ptr,
                            char * _Nonnull out_buf, int32_t buf_len);

/// Send a meeting's recap.md to the configured Notion target.
/// Writes `{"ok":true,"page_id":"...","page_url":"https://..."}` or
/// `{"ok":false,"error":"..."}`. Returns the JSON length, -1 on
/// invalid args.
int32_t dimmy_notion_send_recap(const char * _Nonnull meeting_dir_ptr,
                                char * _Nonnull out_buf, int32_t buf_len);

// ── Gemini CLI (Google account) ───────────────────────
//
// Mirror of the Codex entries: same three-state contract, same integer
// codes. NOT the Gemini desktop app, which has no local API — the CLI is
// the only thing there is to drive.

/// Probe local Gemini CLI state. 0 = ready, 1 = installed-not-signed-in,
/// 2 = not installed.
int32_t dimmy_gemini_cli_status(void);

/// Diagnostic snapshot of the CLI-detection path search. Returns bytes
/// written, -1 on null buf, -2 on too-small buf.
int32_t dimmy_gemini_cli_diagnostics(char * _Nonnull out_buf, int32_t buf_len);

/// Resolved `gemini` binary path. Length on success, 0 if not installed,
/// -1 on invalid args / too-small buffer.
int32_t dimmy_gemini_cli_binary_path(char * _Nonnull out_buf, int32_t buf_len);

/// Launch the CLI in a terminal so the user signs in with Google. There is
/// no `gemini login` subcommand: a first run with no credentials shows the
/// auth picker itself. 0 = spawned, -1 = missing binary, -2 = spawn failure.
int32_t dimmy_gemini_cli_spawn_login(void);

/// Round-trip ping through the CLI. Elapsed ms on success (> 0). Negative
/// is categorical: -1 not installed, -2 not signed in, -3 spawn failure,
/// -4 timeout, -5 non-zero exit, -6 stdout not UTF-8, -7 the CLI reported
/// an error (quota, model) while exiting ZERO, -8 empty response.
int32_t dimmy_gemini_cli_ping(void);

/// The CLI's own message from the last ping, for the -7 case only. Empty
/// otherwise: every other failure's text is redacted in Rust because it
/// could carry a path or a fragment of the transcript.
int32_t dimmy_gemini_cli_last_error(char * _Nonnull out_buf, int32_t buf_len);

/// Invalidate the cached binary lookup and return the fresh status code.
int32_t dimmy_gemini_cli_recheck(void);

// ── Confluence integration ─────────────────────────────

/// Save the Atlassian API token to the AES-256 keystore. Empty string
/// clears it. Returns 0 on success, -1 on failure.
int32_t dimmy_confluence_set_token(const char * _Nonnull token_ptr);

/// Returns 1 if an API token is stored, 0 otherwise. Says nothing about
/// whether it still works.
int32_t dimmy_confluence_has_token(void);

/// Check credentials against the live API. Site and email are passed in
/// rather than read from config, because the connect wizard tests BEFORE
/// it saves; an empty token means "use the stored one". Writes
/// `{"ok":true,"site":"...","account":"..."}` or
/// `{"ok":false,"error":"..."}`. Returns the JSON length, -1 on invalid
/// args.
int32_t dimmy_confluence_test_connection(const char * _Nonnull site_ptr,
                                         const char * _Nonnull email_ptr,
                                         const char * _Nonnull token_ptr,
                                         char * _Nonnull out_buf, int32_t buf_len);

/// Spaces the account can write to, ours first. Empty site/email fall
/// back to config. Writes `{"ok":true,"spaces":[{id,key,name,kind,
/// is_mine}]}`. A real tenant returned 530 of them, so size the buffer
/// generously. Returns the JSON length, -1 on invalid args.
int32_t dimmy_confluence_spaces(const char * _Nonnull site_ptr,
                                const char * _Nonnull email_ptr,
                                char * _Nonnull out_buf, int32_t buf_len);

/// Publish a meeting's recap as a new Confluence page. Writes
/// `{"ok":true,"id":"...","url":"https://..."}` or
/// `{"ok":false,"error":"..."}`. Returns the JSON length, -1 on invalid
/// args.
int32_t dimmy_confluence_send_recap(const char * _Nonnull meeting_dir_ptr,
                                    char * _Nonnull out_buf, int32_t buf_len);

// ── Calendar context ────────────────────────────
//
// Ties a recording to the invite it came from, so the recap can name who
// was invited. Borrows the calendar connector inside the user's own
// `claude` CLI rather than owning an OAuth; see core/src/calendar.rs.
// Every entry degrades to "no context" instead of failing the meeting.

/// Whether calendar context is usable. Writes
/// `{"available":bool,"reason":"ok|disabled|cli_missing|not_logged_in|connector_not_authorised|probe_failed"}`.
/// SLOW — spawns a CLI turn, so never call it on the main thread.
/// Returns the JSON length, -1 on invalid args.
int32_t dimmy_calendar_status(char * _Nonnull out_buf, int32_t buf_len);

/// Invites that could be this recording, best first. Writes
/// `{"ok":true,"candidates":[…]}` or `{"ok":false,"error":"…"}`.
/// SLOW (19-29 s measured): reads the day's calendar through the CLI.
/// Returns the JSON length, -1 on invalid args.
int32_t dimmy_calendar_candidates(const char * _Nonnull meeting_dir_ptr,
                                  char * _Nonnull out_buf, int32_t buf_len);

/// Record the choice. `event_json_ptr` is one candidate's `event` object;
/// NULL or empty means "none of these", which is remembered so the picker
/// does not come back. Returns 1 on success, -1 bad args, -2 write failed.
int32_t dimmy_calendar_assign(const char * _Nonnull meeting_dir_ptr,
                              const char * _Nullable event_json_ptr);

/// What was decided for this meeting, plus the roster line for the recap
/// prompt. Writes
/// `{"answered":bool,"dismissed":bool,"event":{…}|null,"roster_line":"…"}`.
/// Returns the JSON length, -1 on invalid args.
int32_t dimmy_calendar_assignment(const char * _Nonnull meeting_dir_ptr,
                                  char * _Nonnull out_buf, int32_t buf_len);

/// Candidates parked by an earlier lookup, without going near the CLI.
/// This is what lets a reopened meeting window ask a question a closed one
/// could not. Writes `{"ok":true,"candidates":[...]}`, empty when nothing
/// is pending or the question was already answered. Fast.
/// Returns the JSON length, -1 on invalid args.
int32_t dimmy_calendar_pending(const char * _Nonnull meeting_dir_ptr,
                               char * _Nonnull out_buf, int32_t buf_len);

/// Open an interactive `claude` session on /mcp so the user can authorise
/// the connector. Dimmy cannot perform that handshake itself. Returns 1 on
/// spawn, -1 otherwise.
int32_t dimmy_calendar_spawn_setup(void);

// ── whisper Core ML encoder (macOS) ──────────────────────

/// Where the Core ML encoder stands for a whisper model. Writes
/// `{"supported":bool,"available":bool,"present":bool}` — `supported`
/// means this build can use one at all, `available` that upstream
/// publishes one for that architecture, `present` that it is unpacked
/// here. Returns the JSON length, -1 on invalid args.
int32_t dimmy_coreml_encoder_status(const char * _Nonnull filename_ptr,
                                    char * _Nonnull out_buf, int32_t buf_len);

/// Start preparing the Core ML encoder for a whisper model, on demand.
/// Returns 1 when a preparation is now running, 0 when there is nothing
/// to do (no bundle, already prepared, or one is already running), -2
/// when this build has no Core ML support. Non-blocking: the compile
/// itself runs on a background thread and reports via `coreml_prepare`.
int32_t dimmy_coreml_prepare(const char * _Nonnull filename_ptr);

/// Download + unpack the Core ML encoder for a whisper model. Blocking,
/// and reports through the same `model_download_progress` event as the
/// .bin download. Returns 0 on success, -1 on failure, -2 when this
/// build cannot use one (not an error worth showing).
int32_t dimmy_coreml_encoder_download(const char * _Nonnull filename_ptr);

// ── Raw LLM call (bypasses dictation rewrite) ────────────────────

/// Send `prompt` to the configured LLM endpoint without the dictation
/// llm_style wrapper. `model_override` (nullable / empty for "use the
/// configured api_model") lets the caller pick a stronger model for
/// recap quality. Returns response byte length, or:
///   -1 invalid args, -2 missing config, -3 HTTP/parse error.
int32_t dimmy_llm_call_raw(const char * _Nonnull prompt_ptr,
                           const char * _Nullable model_override_ptr,
                           int32_t max_tokens,
                           char * _Nonnull out_buf,
                           int32_t buf_len);

// ── History v2 update hooks ──────────────────────────────────────

/// Backfill the `enhanced_text` column for the row created by the most
/// recent `dimmy_history_save`. Empty/null clears the column. 0 ok, -1 err.
int32_t dimmy_history_update_enhanced(int32_t id, const char * _Nullable text_ptr);

/// Set the `word_timestamps` JSON column (caller serialises the array).
/// Empty/null clears. 0 ok, -1 err.
int32_t dimmy_history_update_word_timestamps(int32_t id, const char * _Nullable json_ptr);

/// Set audio_path + size_bytes when audio retention writes a WAV. Pass
/// null path to unlink. 0 ok, -1 err.
int32_t dimmy_history_update_audio(int32_t id,
                                   const char * _Nullable path_ptr,
                                   int64_t size_bytes);

// ── User dictionary (vocabulary biasing) ─────────────────────────

/// Append `word_ptr` to the user dictionary. Case-insensitive dedupe +
/// persists to config.json. Returns:
///   0  added (new word)
///   1  already present (no-op)
///  -1  invalid args / persistence failure
int32_t dimmy_user_dict_add(const char * _Nonnull word_ptr);

/// Remove all entries matching `word_ptr` (case-insensitive). Returns
/// the count of entries dropped (0 = no match), or -1 on failure.
int32_t dimmy_user_dict_remove(const char * _Nonnull word_ptr);

/// Write the current dictionary to `out_buf` as a JSON array of
/// strings. Returns byte length, -1 invalid args, -2 buf too small.
int32_t dimmy_user_dict_list_json(char * _Nonnull out_buf, int32_t buf_len);

// ── Claude Code subscription login ────────────────────────────
// Use the Anthropic Pro/Team/Max subscription via the local
// `claude` CLI. See core/src/claude_code.rs.

/// Probe local Claude Code state.
///   0 = ready (binary + credentials)
///   1 = installed but not logged in
///   2 = not installed
int32_t dimmy_claude_code_status(void);

/// Resolved path of the `claude` binary, or 0 if not installed.
int32_t dimmy_claude_code_binary_path(char * _Nonnull out_buf, int32_t buf_len);

/// Spawn `claude /login` in a new Terminal window. Returns 0 on
/// success, -1 not installed, -2 spawn failure. Caller polls
/// dimmy_claude_code_status() to detect login completion.
int32_t dimmy_claude_code_spawn_login(void);

/// Send a content-free "ping" prompt through the local CLI to test
/// the end-to-end pipeline. Returns elapsed_ms (always > 0) on
/// success, or a negative error code:
///   -1 not installed, -2 not logged in, -3 spawn failed,
///   -4 timeout (15 s), -5 non-zero exit, -6 invalid utf-8 output.
int32_t dimmy_claude_code_ping(void);

/// Diagnostic snapshot of CLI binary detection — JSON with every
/// candidate path tried, which existed, whether the login-shell
/// fallback found one, and credentials-source label. Used by
/// Settings → About → Diagnostics so a user reporting "claude is
/// installed but Dimmy says NotInstalled" can copy/paste the JSON
/// into a bug report. Returns bytes written, or -1 (null buf) /
/// -2 (buf too small).
int32_t dimmy_claude_code_diagnostics(char * _Nonnull out_buf, int32_t buf_len);

/// JSON snapshot of Node.js detection:
///   {found, path, version, major, meets_minimum}
/// meets_minimum: major >= 18 (claude-code's minimum runtime).
/// Used by the setup wizard's Step 1.
int32_t dimmy_claude_code_node_status(char * _Nonnull out_buf, int32_t buf_len);

/// Invalidate cached binary lookups (claude + node) and return the
/// fresh claude status code (0/1/2). Used by the wizard's "I
/// installed it, recheck" buttons.
int32_t dimmy_claude_code_recheck(void);

/// Codex (OpenAI / ChatGPT subscription) CLI — mirror of the
/// claude_code surface. 0=ready, 1=installed-not-logged-in, 2=not
/// installed.
int32_t dimmy_codex_status(void);
int32_t dimmy_codex_binary_path(char * _Nonnull out_buf, int32_t buf_len);
int32_t dimmy_codex_spawn_login(void);
int32_t dimmy_codex_ping(void);
int32_t dimmy_codex_recheck(void);

/// Kimi Code CLI (Kimi membership), driven over ACP. Same 0/1/2 status
/// contract as Codex. See core/src/kimi_cli.rs.
int32_t dimmy_kimi_status(void);
int32_t dimmy_kimi_diagnostics(char * _Nonnull out_buf, int32_t buf_len);
int32_t dimmy_kimi_binary_path(char * _Nonnull out_buf, int32_t buf_len);
/// The vendor's one-line install command for this OS. Bytes written, -1 on error.
int32_t dimmy_kimi_install_command(char * _Nonnull out_buf, int32_t buf_len);
/// 1 when the CLI's shell is available (always 1 on macOS).
int32_t dimmy_kimi_git_bash_present(void);
int32_t dimmy_kimi_spawn_login(void);
/// Elapsed ms on success (> 0). -1 not installed, -2 not signed in, -3 spawn,
/// -4 timeout, -5 protocol, -6 reported (usage limit), -7 refused, -8 empty.
int32_t dimmy_kimi_ping(void);
/// The plan's models as JSON [{"id","name"}]. Blocks up to 30 s.
/// -1 bad args, -2 buffer too small, -3 not installed / signed in, -4 CLI failed.
int32_t dimmy_kimi_models_json(char * _Nonnull out_buf, int32_t buf_len);
int32_t dimmy_kimi_recheck(void);
/// Kimi Code MCP bridge: registers dimmy-mcp in ~/.kimi-code/mcp.json.
/// Status JSON {kimi_found, registered, binary_exists, config_path}.
int32_t dimmy_kimi_mcp_status(char * _Nonnull out_buf, int32_t buf_len);
/// 0 done; -1 no home, -2 binary missing, -3 mcp.json invalid (untouched), -4 write failed.
int32_t dimmy_kimi_mcp_install(const char * _Nonnull binary_path);
/// 1 removed, 0 nothing to remove, negative on error.
int32_t dimmy_kimi_mcp_uninstall(void);

/// Claude Desktop MCP bridge — JSON snapshot:
///   {installed, install_path?, extension_path?, config_patched,
///    extension_installed, extension_enabled, extension_version?,
///    entry_command?, heartbeat_age_secs?,
///    last_call?{tool,ago_secs,ok,elapsed_ms}}
/// `config_patched` is kept as a legacy alias of `extension_installed`
/// so the host bindings don't need a coordinated rename. Missing
/// fields are omitted, never null — "present" means "known".
int32_t dimmy_claude_desktop_status(char * _Nonnull out_buf, int32_t buf_len);

/// Install Dimmy as a Claude Desktop extension (DXT v0.3 unpacked).
/// Copies the dimmy-mcp binary into the user's Claude Extensions
/// dir, drops a manifest.json + icon.png next to it, flips the
/// per-extension enable flag. Idempotent. Returns 0 on success,
/// negative on categorical errors (-1..-5).
int32_t dimmy_claude_desktop_install(const char * _Nonnull binary_path,
                                     const char * _Nonnull version);

/// Bring an already-installed extension up to this version. rc 1 =
/// refreshed, 0 = nothing to do (not installed, already current, or the
/// old binary is locked by a running Claude Desktop), -1 = bad args.
/// Never installs for a user who has not connected.
int32_t dimmy_claude_desktop_refresh(const char * _Nonnull binary_path,
                                     const char * _Nonnull version);

/// Remove the Dimmy Claude Desktop extension. rc 1 = removed, 0 =
/// nothing to remove (idempotent), negative on error.
int32_t dimmy_claude_desktop_uninstall(void);

/// Track a host-side telemetry event by name with optional JSON
/// properties. Used by the Mac UI to emit categorical events whose
/// trigger is host-side (login outcome polling, file-load source,
/// app-rules add/remove, etc.). Returns 0 emitted, -1 invalid input,
/// -2 unknown event name.
int32_t dimmy_telemetry_track_typed(const char * _Nonnull name_ptr,
                                    const char * _Nullable props_json_ptr);

/// Append a host-side diagnostic line to the shared dimmy.log file logger.
/// Used so macOS capture-path decisions (which otherwise only reach the
/// unified log) land in the file the user can retrieve. No-op on null.
void dimmy_host_log(const char * _Nullable msg_ptr);

/// Push one mic-activity observation from the host's audio-session
/// poll. `mic_active` = 1 iff some process is currently capturing
/// the default microphone (CoreAudio
/// kAudioDevicePropertyDeviceIsRunningSomewhere on Mac), 0 otherwise.
/// `app_id` = lowercase canonical id ("teams"/"zoom"/"slack"/
/// "discord"/"webex") if the host could infer it, NULL otherwise.
/// Returns: 0 = no transition / suppressed, 1 = call_detected emitted,
/// 2 = call_ended emitted, 3 = meeting.stop_suggested emitted,
/// -1 = invalid UTF-8 in app_id.
int32_t dimmy_call_signal(int32_t mic_active, const char * _Nullable app_id);

/// Push one system-audio-activity observation (loopback render-side).
/// AND-combined with mic for the stop-suggestion gate. Calling this
/// once switches the gate to AND-with-sys mode for the lifetime of
/// the state. Returns 0 / 3 / -1 (same semantics).
int32_t dimmy_call_signal_sys(int32_t sys_active, const char * _Nullable app_id);

/// Authoritative "call ended" signal — the host has positive evidence
/// the process that originated the meeting stopped capturing the mic
/// (its audio-input claim disappeared). Bypasses the amplitude-silence
/// heuristic and fires `meeting.stop_suggested` immediately, gated only
/// by the same one-shot + keep-recording cooldown guards. No args
/// (state is global). Returns 3 (stop_suggested emitted) or 0 (no-op).
int32_t dimmy_call_signal_session_ended(void);

/// Arm the stop-suggestion path for a meeting started OUTSIDE the
/// "Record now" nudge — i.e. manually from the meeting window / pill —
/// while a call is detected by the host. Without this the call
/// detector's `recording_active_from_us` stays false and
/// `dimmy_call_signal_session_ended` returns NoChange, so closing the
/// call never suggests stop for a manually-started meeting. Idempotent;
/// returns 1.
int32_t dimmy_call_meeting_started_external(void);

/// Tell the detector whether the host is deterministically watching a
/// meeting-origin process (a detected call app). While `tracked` is 1 the
/// silence-based stop-suggestion is suppressed and only
/// `dimmy_call_signal_session_ended` decides when to offer "stop recording" —
/// this stops the silence heuristic from re-nagging "the call ended" on a
/// live call's quiet stretches. Pass 1 when binding/adopting an origin pid,
/// 0 when clearing it. `dimmy_meeting_stop` also clears it. Returns 0.
int32_t dimmy_call_set_tracked_origin(int32_t tracked);

/// Connected media sockets (RTP over UDP, not DNS/mDNS/QUIC) of the app the
/// process `pid` belongs to, across all its helper processes: is the call
/// still connected after the app let go of its audio? Count, or -1 when it
/// cannot be read. Blocks up to 5 s: never call it on the main thread.
int32_t dimmy_call_live_media(int32_t pid);

/// Whether to end a meeting whose call app released its audio
/// `released_for_secs` ago. `media_now` = `dimmy_call_live_media` result;
/// `saw_media` = 1 when this call ever showed a media socket. Returns
/// 0 keep recording, 1 the call is over, 2 no evidence yet: ask again after
/// `*out_recheck_secs` seconds. `out_recheck_secs` may be NULL.
int32_t dimmy_call_end_verdict(double released_for_secs, int32_t media_now,
                               int32_t saw_media, double * _Nullable out_recheck_secs);

/// Compute a peak-summary JSON `{peaks:[f32;bucket_count], duration_secs}`
/// from any audio file the Rust loader can decode (WAV via hound, m4a
/// / mp3 / aac / flac / ogg via Symphonia). Same role as the in-Swift
/// `WavPeaks.readPeaks`, but multi-format — used by the Mac meeting
/// waveform when the on-disk track is Ogg/Vorbis instead of WAV.
/// Returns bytes written or -1 (bad args) / -2 (decode) / -3 (buf too
/// small — retry with a larger buffer).
int32_t dimmy_compute_audio_peaks(const char * _Nonnull path,
                                  int32_t bucket_count,
                                  char * _Nonnull out_buf,
                                  int32_t buf_len);

/// Decode any supported audio file (WAV via hound, m4a/mp3/aac/flac/ogg
/// via Symphonia) and write it as a real mono int16 WAV at the
/// source's native sample rate. Used by AudioPlaybackBar to play
/// Ogg/Vorbis meetings via AVAudioPlayer (which doesn't decode Ogg
/// natively on macOS) — the bar decodes to a tmp WAV first. Returns
/// the dst file size on success, or -1 (bad args) / -2 (decode) /
/// -3 (WAV write).
int32_t dimmy_decode_audio_to_wav(const char * _Nonnull src,
                                  const char * _Nonnull dst);

/// Record the user's response to a call/stop nudge.
/// `response` ∈ {"record_now","not_now","never","timeout",
/// "stop_and_recap","keep_recording","stop_timeout"}.
/// 0 ok, -1 null/invalid encoding, -2 unknown response string.
int32_t dimmy_call_signal_response(const char * _Nullable app_id,
                                   const char * _Nonnull response);

/// JSON snapshot of the call-detector state (enabled, excluded apps,
/// active cooldowns, current_app). Bytes written, -1 null buf,
/// -2 buf too small.
/// The OS says nobody holds the microphone. Different in kind from
/// dimmy_call_signal(0, ...), which only means "I saw no capture sessions".
/// Releases the hold taken after a stop with no interval to wait out. A host
/// without such a fact never calls this and keeps the old behaviour.
int32_t dimmy_call_mic_confirmed_free(void);

int32_t dimmy_call_detector_state(char * _Nonnull out_buf, int32_t buf_len);

/// Returns 1 if the two combos conflict (one is a subset of the other
/// so pressing one would also fire the other), else 0. A null / empty /
/// unparseable combo never conflicts. Used by the Mac command-hotkey
/// recorder to reject overlap with the dictation or dictionary
/// shortcut before saving. The combo grammar matches the Rust
/// `parse_combo` parser: tokens separated by `+`, modifiers
/// `ctrl|shift|cmd|win|opt|alt`, non-modifier keys by name
/// (`a`-`z`, `0`-`9`, `f1`-`f12`, `space`, `tab`, `enter`, `esc`,
/// `backspace`, `num0`-`num9`). Examples: `"cmd+shift+d"`, `"cmd+opt"`.
int32_t dimmy_hotkey_combos_conflict(const char * _Nullable a,
                                     const char * _Nullable b);

/// Shortcut recorder behind the "set shortcut" sheet. `target` =
/// dictation | command | meeting | dictionary; `current_json` = the four
/// configured combos keyed the same way. Every change arrives as a
/// `hotkey_recorder` event. Returns 0, -1 bad target, -2 bad JSON.
int32_t dimmy_hotkey_recorder_start(const char * _Nullable target,
                                    const char * _Nullable current_json);
void dimmy_hotkey_recorder_stop(void);
/// 1 while a sheet is recording: the event taps step aside.
int32_t dimmy_hotkey_recorder_is_active(void);
/// Feed one key from the sheet's monitors (macOS keycode). 1 = it belongs
/// to the shortcut (consume it), 0 = let the sheet have it.
int32_t dimmy_hotkey_recorder_key(uint32_t native_code, int32_t is_down);

/// The dictation session state machine (core/src/dictation_session.rs).
/// input 1 press | 2 release | 3 stop | 4 start failed | 5 delivered |
/// 6 cancel; kind 0 dictation | 1 command; mode 0 toggle | 1 hold.
/// Returns 0 nothing | 1 start | 2 finish | 3 discard | 4 busy | -1 bad.
int32_t dimmy_dictation_input(int32_t input, int32_t kind, int32_t mode);
/// 0 idle | 1 recording | 2 finishing.
int32_t dimmy_dictation_phase(void);

// ── Telegram inbox source ───────────────────────────────────────────
// Rust core/src/telegram.rs — the "Saved Messages audio inbox". Every
// entry exists regardless of the `telegram` cargo feature (stable C ABI)
// and returns -100 when the core was built without it. Outcomes are
// async, delivered via the telegram_state / _pending / _audio / _error
// events on the existing event callback.

/// Master start/stop of the Telegram worker thread. Idempotent.
void dimmy_telegram_set_enabled(int32_t enabled);

/// Request a login code for `phone` (E.164). 0 queued, -1 arg/channel,
/// -100 not compiled. Success emits telegram_state {phase:"wait_code"}.
int32_t dimmy_telegram_start_login(const char * _Nonnull phone);

/// Begin QR login. Emits telegram_qr {size, modules, expires_in} and
/// telegram_state {phase:"wait_qr"}, refreshed until scanned. 0/-1/-100.
int32_t dimmy_telegram_start_qr_login(void);

/// Abandon a login in progress; emits telegram_state {phase:"logged_out"}.
/// 0/-1/-100.
int32_t dimmy_telegram_cancel_login(void);

/// Submit the login code (after phase=wait_code). 0/-1/-100.
int32_t dimmy_telegram_submit_code(const char * _Nonnull code);

/// Submit the 2FA cloud password (after phase=wait_password). 0/-1/-100.
int32_t dimmy_telegram_submit_password(const char * _Nonnull password);

/// Sign out; emits telegram_state {phase:"logged_out"}. 0/-1/-100.
int32_t dimmy_telegram_logout(void);

/// Accept a pending audio: download it, then emit telegram_audio {path}.
/// 0/-1/-100.
int32_t dimmy_telegram_process(int32_t msg_id);

/// Reject a pending audio without processing (never re-offered). 0/-1/-100.
int32_t dimmy_telegram_dismiss(int32_t msg_id);

/// Reply to a Telegram audio inside Saved Messages. 0/-1/-100.
int32_t dimmy_telegram_reply(int32_t msg_id, const char * _Nonnull text);

/// Mark an audio fully handled after the host transcribed it. 0/-1/-100.
int32_t dimmy_telegram_mark_processed(int32_t msg_id);

/// JSON status snapshot {compiled,has_credentials,phase,account,pending}.
/// Bytes written / needed-size; standard out_buf/buf_len contract.
int32_t dimmy_telegram_status(char * _Nonnull out_buf, int32_t buf_len);

/// JSON array of pending audio {msg_id,filename,date,size}. "[]" when empty.
int32_t dimmy_telegram_pending(char * _Nonnull out_buf, int32_t buf_len);

/// Terminal setup tool for AI assistants (`Dimmy --setup ...`). argv holds
/// the commands only, no program name. Prints JSON to stdout; returns the
/// process exit code.
int32_t dimmy_setup_cli(int32_t argc, const char * _Nonnull const * _Nonnull argv);

#endif /* DimmyFFI_h */
