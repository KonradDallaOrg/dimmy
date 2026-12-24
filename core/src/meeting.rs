//! Long-form meeting-mode recording.
//!
//! Distinct from the live-dictation path in two ways:
//! 1. **Streaming-to-disk**: the WAV is written incrementally as the
//!    user speaks (~115 MB / hour at 16 kHz mono int16). Memory stays
//!    bounded regardless of meeting length, and a `.recording` marker
//!    file lets a future startup detect crashed sessions and offer
//!    recovery.
//! 2. **Post-process pipeline**: at stop, the full transcript is sent
//!    to the LLM once to produce a structured artifact (recap +
//!    action items + optional translation). Live captioning happens
//!    via the same chunked engine the dictation path uses, with a
//!    longer chunk window (15 s) tuned for context not interactivity.
//!
//! On-disk layout per meeting (`<config>/meetings/<id>/`):
//! - `audio.wav`        — 16 kHz mono int16 stream, finalized at stop
//! - `transcripts.txt`  — one line per chunk, prefixed with `[ts_ms]`
//! - `meta.json`        — start_ts, sample_rate, last_chunk_ts (live)
//! - `recap.md`         — post-stop LLM output (only after stop)
//! - `actions.json`     — post-stop LLM output (only after stop)
//! - `.recording`       — marker file deleted on clean stop;
//!                        presence at startup → "recover meeting?"
//!
//! Identifiers are RFC4122 v4 UUIDs so two meetings started on the
//! same wall-clock second don't collide.

use std::fs::{File, OpenOptions};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Default chunk window for live transcript when the user hasn't
/// configured `meeting_chunk_secs`. Cloud STT (Groq / OpenAI / Deepgram)
/// happily takes 60 s, so longer chunks give the LLM more context and
/// reduce per-call overhead at the cost of later transcript visibility.
/// Override at runtime via the AppState.meeting_chunk_secs config knob.
const DEFAULT_CHUNK_SECS: f32 = 15.0;
const DEFAULT_OVERLAP_MS: u32 = 500;
/// Window for Nemotron, which streams: each window only carries the audio
/// since the last one into a stream that is already open, so a short window
/// is what makes the transcript live. Half a second: the model consumes
/// 320 ms chunks, so the text never trails the voice by more than this.
const NEMOTRON_WINDOW_SECS: f32 = 0.5;
/// Its queue, in windows: a minute of backlog before anything is dropped. The
/// point of a stream is that a slow patch catches up; `STT_QUEUE_DEPTH` is
/// sized for 15 s windows and would be two seconds here. Each job holds one
/// second of audio per track, so this tops out around 90 MB.
const NEMOTRON_QUEUE_DEPTH: usize = 120;
const FSYNC_INTERVAL: Duration = Duration::from_secs(1);
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Outcome of a time-bounded thread join.
#[derive(Debug)]
pub(crate) enum BoundedJoin<T> {
    Done(T),
    Panicked,
    TimedOut,
}

/// Join `handle` but never block longer than `timeout`. If the joined
/// thread is wedged — e.g. pinned on the macOS 26 CoreAudio HAL
/// process-global lock during stream/tap teardown — this returns
/// `TimedOut` and leaves the thread running detached instead of hanging
/// the caller forever. This is the invariant that keeps `dimmy_meeting_stop`
/// (and therefore the whole app) from freezing on a stuck meeting worker.
pub(crate) fn join_bounded<T: Send + 'static>(
    handle: JoinHandle<T>,
    timeout: Duration,
) -> BoundedJoin<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(handle.join());
    });
    match rx.recv_timeout(timeout) {
        Ok(Ok(v)) => BoundedJoin::Done(v),
        Ok(Err(_)) => BoundedJoin::Panicked,
        Err(_) => BoundedJoin::TimedOut,
    }
}

/// Which meeting may touch the shared capture buffers.
///
/// Stop takes a meeting out of the global slot at once, so the next one can
/// start while the previous worker is still finishing - and a worker stalled
/// on a slow disk or a loaded machine can wake up after the next meeting has
/// cleared the buffers and started filling them. Acting on its own cursors it
/// would pad the new system track and drain audio the new meeting has not
/// written yet. Every meeting claims the buffers (`crate::capture`) before it
/// touches them; a worker that has lost the claim leaves them alone.
/// One atomic load: the capture loop never takes a lock.
fn owns_capture_buffers(claim: u64) -> bool {
    crate::capture::meeting_owns(claim)
}

/// Snapshot of the user's STT preferences taken at meeting-start time.
/// Worker uses this to route each chunk to the SAME backend the
/// dictation pipeline would use (cloud or local), so meeting and
/// dictation never disagree on which engine transcribes.
#[derive(Clone, Debug)]
pub struct SttSnapshot {
    pub mode: String, // "cloud" | "local"
    pub api_url: String,
    pub api_model: String,
    pub api_key: Option<String>, // None for local
    pub prompt: String,
    pub local_model: String, // whisper filename, looked up in models/ dir
    /// Local STT backend: "whisper" | "parakeet" | "whistle". Mirrors the
    /// `local_stt_backend` config knob the dictation chunked path
    /// already honours. Defaults to "whisper" when missing.
    pub local_backend: String,
    pub language: String,
    /// User-configurable chunk window — falls back to DEFAULT_CHUNK_SECS
    /// when None (e.g. older callers).
    pub chunk_secs: Option<f32>,
    /// Mirrors the `preprocessing_enabled` config knob. Combined with `mode`
    /// it decides whether each chunk gets the RNNoise VAD trim before the
    /// model sees it — the same rule the batch dictation path applies
    /// (`preprocess_route(..) == Full`).
    pub preprocessing_enabled: bool,
    /// Label speakers while recording (diarization on, model on disk, local
    /// STT). When the live run covers the whole meeting the stop returns a
    /// labelled transcript and no second pass is needed.
    pub speaker_labels: bool,
}

/// Encode 16 kHz mono f32 PCM into an in-memory WAV byte buffer suitable
/// for cloud STT upload. No I/O — pure computation.
fn pcm16k_to_wav_bytes(pcm_16k: &[f32]) -> Vec<u8> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 16_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut cursor = std::io::Cursor::new(Vec::<u8>::new());
    if let Ok(mut w) = hound::WavWriter::new(&mut cursor, spec) {
        for s in pcm_16k {
            let clamped = s.clamp(-1.0, 1.0);
            let i = (clamped * i16::MAX as f32) as i16;
            let _ = w.write_sample(i);
        }
        let _ = w.finalize();
    }
    cursor.into_inner()
}

/// A single meeting audio track sink. Records to **Ogg/Vorbis** (compact,
/// ~10× smaller than int16 WAV) when libvorbis initialises; falls back to
/// int16 **WAV** per-track if the encoder can't start, so recording never
/// fails for lack of the codec. The on-disk extension reflects the chosen
/// format (`.ogg` vs `.wav`) — the host handles both: old meetings are
/// `.wav`, and re-transcription + waveform peaks decode either format via
/// the shared Symphonia/hound path (`dimmy_transcribe_file`,
/// `dimmy_compute_audio_peaks`).
enum TrackSink {
    // Sink is the raw `File` (no userspace BufWriter): `encode_audio_block`
    // writes complete Ogg pages straight to the OS as they're produced, so
    // an app crash mid-meeting loses nothing already encoded (the file is a
    // valid, decodable Ogg stream up to the last page — just missing the
    // end-of-stream marker, which Symphonia tolerates).
    // Boxed: the Vorbis encoder is far larger than the WAV writer, so an
    // unboxed variant bloats every TrackSink to the encoder's size
    // (clippy `large_enum_variant`).
    Ogg(Box<vorbis_rs::VorbisEncoder<File>>),
    Wav(hound::WavWriter<std::io::BufWriter<File>>),
}

impl TrackSink {
    /// Create a mono sink for `<dir>/<base>`: tries `<base>.ogg`, falls
    /// back to `<base>.wav` if the Vorbis encoder can't initialise.
    fn create(dir: &std::path::Path, base: &str, sample_rate: u32) -> Result<TrackSink, String> {
        // Ogg/Vorbis recording is enabled on Windows + macOS — both
        // host UIs now resolve `.ogg` with `.wav` fallback (playback +
        // waveform peaks + regenerate-transcript) via their respective
        // helpers (`MeetingViewModel.resolveMeetingAudio` on Mac,
        // `MeetingRecapHelpers.ResolveAudioTrack` on Win). Linux UI
        // hasn't caught up yet → stays on WAV until it does. `cfg!`
        // (not `#[cfg]`) keeps BOTH arms compiling on every target so
        // CI lints / type-checks the Ogg path even on Linux builds.
        if cfg!(any(target_os = "windows", target_os = "macos")) {
            let rate = std::num::NonZeroU32::new(sample_rate.max(1))
                .unwrap_or_else(|| std::num::NonZeroU32::new(48_000).unwrap());
            let mono = std::num::NonZeroU8::new(1).unwrap();
            let ogg_path = dir.join(format!("{base}.ogg"));
            match File::create(&ogg_path) {
                Ok(f) => match vorbis_rs::VorbisEncoderBuilder::new(rate, mono, f) {
                    Ok(mut builder) => {
                        // Default quality (0.5, ~80 kbit/s) rolls off highs and
                        // adds warble — inaudible on speech, but it makes the
                        // meeting loopback (music / system audio) sound muffled
                        // next to the source. Bump to 0.8 for faithful tracks.
                        builder.bitrate_management_strategy(
                            vorbis_rs::VorbisBitrateManagementStrategy::QualityVbr {
                                target_quality: 0.8,
                            },
                        );
                        match builder.build() {
                            Ok(enc) => return Ok(TrackSink::Ogg(Box::new(enc))),
                            Err(e) => {
                                crate::log(&format!(
                                    "[Meeting] vorbis build {base}.ogg failed: {e}; using WAV"
                                ));
                                let _ = std::fs::remove_file(&ogg_path);
                            }
                        }
                    }
                    Err(e) => {
                        crate::log(&format!(
                            "[Meeting] vorbis init {base}.ogg failed: {e}; using WAV"
                        ));
                        let _ = std::fs::remove_file(&ogg_path);
                    }
                },
                Err(e) => crate::log(&format!(
                    "[Meeting] create {base}.ogg failed: {e}; using WAV"
                )),
            }
        }
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: sample_rate.max(1),
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let w = hound::WavWriter::create(dir.join(format!("{base}.wav")), spec)
            .map_err(|e| format!("wav create {base}.wav: {e}"))?;
        Ok(TrackSink::Wav(w))
    }

    /// Append a window of mono f32 samples. Ogg encodes directly; WAV
    /// clamps to [-1, 1] and converts to int16.
    fn write(&mut self, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        match self {
            TrackSink::Ogg(enc) => {
                if let Err(e) = enc.encode_audio_block([samples]) {
                    crate::log(&format!("[Meeting] vorbis encode failed: {e}"));
                }
            }
            TrackSink::Wav(w) => {
                for s in samples {
                    let clamped = s.clamp(-1.0, 1.0);
                    let _ = w.write_sample((clamped * i16::MAX as f32) as i16);
                }
            }
        }
    }

    /// Flush buffered data. Ogg writes pages incrementally inside
    /// `write`, so only the WAV path needs an explicit flush.
    fn flush(&mut self) {
        if let TrackSink::Wav(w) = self {
            let _ = w.flush();
        }
    }

    /// Finalise the stream (Ogg trailer / WAV header) and close.
    ///
    /// Returns the failure instead of swallowing it: a finalize error
    /// (classically disk-full while rewriting the RIFF size header)
    /// means the file on disk is INCOMPLETE — the caller must surface
    /// that in `MeetingResult.error` so the user learns the recording
    /// is damaged now, not when the recap mysteriously fails later.
    fn finalize(self) -> Result<(), String> {
        match self {
            TrackSink::Ogg(enc) => enc.finish().map(|_| ()).map_err(|e| {
                let msg = format!("vorbis finish failed: {e}");
                crate::log(&format!("[Meeting] {msg}"));
                msg
            }),
            TrackSink::Wav(w) => w.finalize().map_err(|e| {
                let msg = format!("wav finalize failed: {e}");
                crate::log(&format!("[Meeting] {msg}"));
                msg
            }),
        }
    }
}

pub struct MeetingSession {
    id: String,
    dir: PathBuf,
    cancel: Arc<AtomicBool>,
    /// User-driven pause toggle. While true, the worker leaves
    /// audio_buffer / audio_buffer_secondary growing (cpal callbacks
    /// keep firing — we don't bounce the streams) but stops draining
    /// them, stops writing to the WAV files, and stops emitting STT
    /// chunks. On resume the worker advances last_processed +
    /// samples_written past the paused window so the gap doesn't end
    /// up in the audio file or in the transcript timeline.
    paused: Arc<AtomicBool>,
    handle: Option<JoinHandle<MeetingResult>>,
    /// This meeting's claim on the capture buffers (`crate::capture`).
    claim: u64,
}

#[derive(Clone, Debug)]
pub struct MeetingResult {
    pub id: String,
    pub dir: PathBuf,
    pub transcript: String,
    pub duration_secs: f64,
    pub chunk_count: u32,
    pub error: Option<String>,
    /// The transcript already carries speaker labels from the live run.
    pub speakers_labeled: bool,
}

impl MeetingSession {
    /// Create the meeting directory + marker, open audio.wav writer,
    /// spawn the worker thread. The worker keeps reading from
    /// `audio_buffer` (which the cpal callback fills concurrently)
    /// and writes / transcribes incrementally until `stop()` is called.
    pub fn start(
        audio_buffer: Arc<Mutex<Vec<f32>>>,
        audio_buffer_secondary: Arc<Mutex<Vec<f32>>>,
        device_sample_rate: u32,
        system_sample_rate: u32,
        source: crate::audio::AudioSource,
        stt: SttSnapshot,
    ) -> Result<Self, String> {
        let claim =
            crate::capture::claim_meeting().map_err(|busy| format!("capture busy: {busy:?}"))?;
        Self::start_claimed(
            claim,
            audio_buffer,
            audio_buffer_secondary,
            device_sample_rate,
            system_sample_rate,
            source,
            stt,
        )
        .inspect_err(|_| {
            crate::capture::meeting_released(claim, &[]);
        })
    }

    /// `start` for a caller that already claimed the capture (the FFI claims
    /// before it clears the buffers and starts the streams).
    pub fn start_claimed(
        claim: u64,
        audio_buffer: Arc<Mutex<Vec<f32>>>,
        audio_buffer_secondary: Arc<Mutex<Vec<f32>>>,
        device_sample_rate: u32,
        system_sample_rate: u32,
        source: crate::audio::AudioSource,
        stt: SttSnapshot,
    ) -> Result<Self, String> {
        assert!(claim > 0, "a meeting starts with a capture claim");
        assert!(
            device_sample_rate > 0,
            "device_sample_rate must be positive"
        );
        // Fresh session: the capture gate must be open regardless of how
        // the previous session ended (belt — stop() already clears it).
        crate::audio::MEETING_CAPTURE_GATED.store(false, Ordering::SeqCst);
        let id = uuid_v4_simple();
        let dir = crate::meetings_dir()
            .ok_or_else(|| "config dir unavailable".to_string())?
            .join(&id);
        std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir {:?}: {}", dir, e))?;

        // Marker file — deleted on clean stop, leftover after a crash.
        let marker = dir.join(".recording");
        std::fs::write(&marker, "1").map_err(|e| format!("marker write: {}", e))?;

        let meta_initial = serde_json::json!({
            "schema": META_SCHEMA,
            "stage": "recording",
            "id": id,
            "started_at": SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0),
            "device_sample_rate": device_sample_rate,
            "chunk_secs": DEFAULT_CHUNK_SECS,
            "overlap_ms": DEFAULT_OVERLAP_MS,
        });
        std::fs::write(
            dir.join("meta.json"),
            serde_json::to_string_pretty(&meta_initial).unwrap_or_default(),
        )
        .map_err(|e| format!("meta write: {}", e))?;

        // Audio capture is now stored at the device's NATIVE sample
        // rate (typically 48 kHz on modern systems) instead of being
        // downsampled to 16 kHz on disk. Music / YouTube no longer
        // sounds telephone-ish on playback. STT chunks are downsampled
        // to 16 kHz only at inference time; what's on disk is the full
        // bandwidth signal.
        //
        // In Mix mode we also write two separate per-track files so
        // the user (and a future diarization pass) can reprocess the
        // streams independently:
        //   - audio.wav         = mix (mic + system, what you hear)
        //   - audio_mic.wav     = AEC-cleaned mic only
        //   - audio_system.wav  = raw loopback only (Mix mode only)
        // Per-track WAV files use their RESPECTIVE device's native rate.
        // audio_mic.wav  -> primary device (the mic) sr
        // audio_system.wav -> loopback device sr (typically 48 kHz on
        //                     speakers, but lower with some BT setups)
        // audio.wav (mix) -> primary's sr; per-sample mix synchronises to
        //                    primary's clock so mic content is correct.
        //                    System content in the mix may be slightly
        //                    rate-distorted when system_sample_rate differs;
        //                    the per-track audio_system.wav stays the
        //                    source of truth for system audio and plays
        //                    back at correct speed.
        crate::log(&format!(
            "[Meeting] audio tracks: mic={} Hz, system={} Hz (Ogg/Vorbis, WAV fallback)",
            device_sample_rate, system_sample_rate
        ));
        // Track sinks are created INSIDE the worker thread (the Vorbis
        // encoder holds raw libvorbis pointers and is !Send, so it can't
        // be moved across the spawn boundary). The worker owns them end
        // to end.

        let cancel = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let cancel_w = cancel.clone();
        let paused_w = paused.clone();
        let dir_w = dir.clone();
        let id_w = id.clone();

        let handle = thread::Builder::new()
            .name(format!("meeting-{}", &id[..8]))
            .spawn(move || {
                worker_loop(
                    audio_buffer,
                    audio_buffer_secondary,
                    device_sample_rate,
                    system_sample_rate,
                    source,
                    stt,
                    dir_w,
                    id_w,
                    cancel_w,
                    paused_w,
                    claim,
                )
            })
            .map_err(|e| format!("spawn meeting worker: {}", e))?;

        crate::log(&format!("[Meeting] started id={} dir={:?}", id, dir));
        crate::telemetry::track(crate::telemetry::Event::MeetingStarted);
        Ok(Self {
            id,
            dir,
            cancel,
            paused,
            handle: Some(handle),
            claim,
        })
    }

    /// Pause the meeting. Idempotent: a second pause while already
    /// paused is a no-op (no double markers in transcripts.txt).
    /// Returns true if the state actually flipped, false if it was
    /// already paused.
    pub fn pause(&self) -> bool {
        let was_paused = self.paused.swap(true, Ordering::SeqCst);
        if !was_paused {
            // Gate every capture append while paused: the resume cursor-jump
            // discards the paused window anyway, so buffering it is pure RAM
            // waste (~345 MB/h at 48 kHz). Audit 2026-07-02.
            crate::audio::MEETING_CAPTURE_GATED.store(true, Ordering::SeqCst);
            crate::log(&format!("[Meeting] pause id={}", self.id));
            crate::telemetry::track(crate::telemetry::Event::MeetingPaused);
            true
        } else {
            false
        }
    }

    /// Resume after pause. Idempotent. Returns true if the state
    /// actually flipped (i.e. we WERE paused).
    pub fn resume(&self) -> bool {
        let was_paused = self.paused.swap(false, Ordering::SeqCst);
        if was_paused {
            crate::audio::MEETING_CAPTURE_GATED.store(false, Ordering::SeqCst);
            crate::log(&format!("[Meeting] resume id={}", self.id));
            crate::telemetry::track(crate::telemetry::Event::MeetingResumed);
            true
        } else {
            false
        }
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    /// Signal the worker, join, finalize. Returns the result bundle —
    /// caller is then expected to invoke the post-processing pipeline
    /// (LLM recap + actions) and persist the artifacts.
    pub fn stop(mut self) -> MeetingResult {
        // Never leave the capture gate latched — a stop-while-paused
        // would otherwise silence the NEXT recording's buffers.
        crate::audio::MEETING_CAPTURE_GATED.store(false, Ordering::SeqCst);
        self.cancel.store(true, Ordering::SeqCst);
        let handle = self.handle.take();
        // Bounded join. The worker normally exits within one chunk's STT
        // time after `cancel`, but on macOS 26 (Tahoe) a CoreAudio HAL
        // wedge during stream teardown can pin any thread that touches the
        // HAL indefinitely. A naked `h.join()` there would hang
        // `dimmy_meeting_stop` forever and freeze the caller. Joining on a
        // helper thread with a timeout guarantees stop ALWAYS returns: a
        // truly wedged worker leaks one thread and yields a partial recap
        // instead of freezing the app (Francesco, 2026-07-06).
        let result = match handle {
            Some(h) => match join_bounded(h, Duration::from_secs(120)) {
                BoundedJoin::Done(r) => r,
                BoundedJoin::Panicked => MeetingResult {
                    id: self.id.clone(),
                    dir: self.dir.clone(),
                    transcript: String::new(),
                    duration_secs: 0.0,
                    chunk_count: 0,
                    error: Some("worker panicked".into()),
                    speakers_labeled: false,
                },
                BoundedJoin::TimedOut => {
                    crate::log("[Meeting] stop join TIMED OUT — worker wedged (likely a CoreAudio HAL lock); returning partial result so the app never freezes");
                    crate::telemetry::track(crate::telemetry::Event::MeetingStopTimeout);
                    MeetingResult {
                        id: self.id.clone(),
                        dir: self.dir.clone(),
                        transcript: String::new(),
                        duration_secs: 0.0,
                        chunk_count: 0,
                        error: Some(
                            "meeting stop timed out (audio subsystem wedged); recap may be incomplete"
                                .into(),
                        ),
                        speakers_labeled: false,
                    }
                }
            },
            None => MeetingResult {
                id: self.id.clone(),
                dir: self.dir.clone(),
                transcript: String::new(),
                duration_secs: 0.0,
                chunk_count: 0,
                error: Some("worker never started".into()),
                speakers_labeled: false,
            },
        };
        // Marker is removed only on clean exit so a crash leaves it.
        let _ = std::fs::remove_file(self.dir.join(".recording"));
        crate::log(&format!(
            "[Meeting] stopped id={} duration={:.1}s chunks={} err={:?}",
            result.id, result.duration_secs, result.chunk_count, result.error
        ));
        // Bucketed stop metrics — never the raw count.
        let word_count = result.transcript.split_whitespace().count() as u32;
        crate::telemetry::track(crate::telemetry::Event::MeetingStopped {
            duration_bucket: crate::telemetry::sanitize::bucket_audio_secs(result.duration_secs),
            words_bucket: crate::telemetry::sanitize::bucket_word_count(word_count),
            // The recap fires later in the C#/Swift host after stop()
            // returns — emitted separately via the typed dispatcher
            // when it actually completes. We only know here that the
            // user pressed Stop, not whether the recap pipeline ran.
            had_recap: false,
        });
        result
    }

    /// This meeting's claim on the capture buffers.
    pub fn claim(&self) -> u64 {
        self.claim
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn dir(&self) -> &std::path::Path {
        &self.dir
    }
}

/// Read `buf[start..end]`, zero-filling any portion past `buf.len()`.
/// Always returns exactly `end - start` samples so the meeting's three WAV
/// writers stay in lockstep even when one source has no samples for this
/// window (e.g. the mic track on a microphone-less machine).
fn slice_or_zeros(buf: &[f32], start: usize, end: usize) -> Vec<f32> {
    assert!(
        start <= end,
        "slice_or_zeros: start {} > end {}",
        start,
        end
    );
    let win = end - start;
    let mut out = Vec::with_capacity(win);
    let avail_end = end.min(buf.len());
    if start < avail_end {
        out.extend_from_slice(&buf[start..avail_end]);
    }
    out.resize(win, 0.0);
    assert_eq!(
        out.len(),
        win,
        "slice_or_zeros postcondition: window length"
    );
    out
}

/// One-time decision: should the meeting clock off the SECONDARY (system)
/// track instead of the primary (mic)? True only when the mic has produced
/// NOTHING yet AND the system track has already accumulated `mic_grace`
/// samples — i.e. there is definitively no microphone (a present mic always
/// fills the primary buffer within a fraction of a second of capture start).
/// The caller latches the result so a mic that starts a beat late still
/// clocks on the mic (no samples lost) and the clock never flip-flops.
fn no_mic_detected(primary_len: usize, secondary_len: usize, mic_grace: usize) -> bool {
    primary_len == 0 && secondary_len >= mic_grace
}

/// How far the mic may trail the system track before the gap is filled with
/// silence. The same 2 s the no-mic latch above allows a mic to show up in:
/// far above callback jitter and a stream rebuild, far below "the meeting is
/// not being written".
const MIC_LAG_TOLERANCE_SECS: usize = 2;

/// Zeros to append to the mic buffer so the system track does not wait for it.
///
/// The writer advances on the mic, so a mic that delivers less than real time
/// throttles the SYSTEM track to its pace and leaves the rest in RAM, gone at
/// stop. Seen 2026-11-05: a Bluetooth headset mic muted from the keyboard
/// delivered about a quarter of real time for most of a 65-minute call while
/// the call came through the loopback perfectly; 950 s of 3917 s reached the
/// disk.
/// `align_secondary` already covers the other direction (system late, mic
/// on time). This is its mirror, with a tolerance so a healthy mic is never
/// touched.
fn mic_lag_padding(primary_len: usize, secondary_len: usize, tolerance: usize) -> usize {
    let lag = secondary_len.saturating_sub(primary_len);
    let pad = if lag > tolerance { lag } else { 0 };
    assert!(
        pad == 0 || primary_len + pad == secondary_len,
        "mic_lag_padding: pad {pad} must bring mic {primary_len} level with system {secondary_len}"
    );
    pad
}

/// What a finished meeting captured, for the stop-time guard.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Captured {
    /// Samples on disk, silence Dimmy added included.
    written: usize,
    /// Samples each source delivered, that silence excluded.
    mic: i64,
    system: i64,
    /// Active ms before the first sample of each source; None: never.
    mic_open_ms: Option<u64>,
    system_open_ms: Option<u64>,
}

#[cfg(test)]
static LAST_CAPTURED: Mutex<Option<Captured>> = Mutex::new(None);

#[derive(Debug, PartialEq)]
struct CaptureRatio {
    ratio: f64,
    /// The time the ratio is of.
    counted_secs: f64,
    mic_pct: u32,
    system_pct: u32,
    mic_open: &'static str,
}

/// Audio on disk against active time, and what each source delivered of it.
/// `None` under 5 s, where jitter alone moves the bucket.
fn capture_ratio(c: &Captured, rate: u32, active_secs: f64) -> Option<CaptureRatio> {
    assert!(rate > 0, "capture_ratio: rate must be positive");
    // The time the devices need to open is not lost audio, but only when the
    // mic did open: without one, a late system track must not read as whole.
    // Past 5 s it is a failure to open, and that is lost audio.
    let opening_ms = c
        .mic_open_ms
        .map(|mic| mic.min(c.system_open_ms.unwrap_or(mic)))
        .unwrap_or(0)
        .min(5_000);
    let counted_secs = active_secs - opening_ms as f64 / 1000.0;
    if counted_secs <= 5.0 {
        return None;
    }
    let of_counted = |samples: f64| samples / rate as f64 / counted_secs;
    let pct = |samples: i64| ((of_counted(samples as f64) * 10.0).round() * 10.0) as u32;
    let ratio = of_counted(c.written as f64);
    assert!(
        ratio.is_finite(),
        "capture_ratio: {c:?} over {active_secs}s"
    );
    Some(CaptureRatio {
        ratio,
        counted_secs,
        mic_pct: pct(c.mic),
        system_pct: pct(c.system),
        mic_open: match c.mic_open_ms {
            None => "never",
            ms => crate::telemetry::sanitize::bucket_mic_open_ms(ms),
        },
    })
}

/// Soft-knee limiter: linear below ±KNEE, tanh-compressed above so a loud
/// mic+system overlap rounds off smoothly instead of hard-clipping to ±1.0
/// (which produces audible clicks / "distorted" peaks on music). Output is
/// always strictly inside (-1, 1).
fn soft_clip(x: f32) -> f32 {
    const KNEE: f32 = 0.8;
    let a = x.abs();
    if a <= KNEE {
        x
    } else {
        let over = (a - KNEE) / (1.0 - KNEE);
        (KNEE + (1.0 - KNEE) * over.tanh()).copysign(x)
    }
}

/// Mix two equal-length per-track windows into the meeting's `audio.wav`
/// stream: `mic[i] + system[i]` passed through `soft_clip`. Unity gain on
/// both tracks (real meetings need full mic voice); the soft limiter only
/// engages on peaks above the knee, replacing the old hard clamp. Both
/// inputs come from `slice_or_zeros`, so they're guaranteed equal length.
fn mix_windows(mic: &[f32], system: &[f32]) -> Vec<f32> {
    assert_eq!(
        mic.len(),
        system.len(),
        "mix_windows: mic/system window length mismatch"
    );
    mic.iter()
        .zip(system.iter())
        .map(|(&m, &s)| soft_clip(m + s))
        .collect()
}

/// Don't touch the buffer until at least this much is provably finished
/// with. Draining is a memmove of the retained tail under the capture lock,
/// so doing it every 100 ms tick would pay the cost constantly for nothing;
/// at 10 s the tail stays a few MiB and the memmove is well under a
/// millisecond, which the cpal callback can absorb.
const DRAIN_THRESHOLD_SAMPLES: usize = 48_000 * 10;

/// How many leading samples are provably finished with — written to disk AND
/// past the window the next chunk will read.
///
/// Two cursors index the same buffer and they do NOT move together: the
/// writer runs ahead, the chunk extractor trails it by up to a chunk, and
/// the next extraction starts `overlap` samples BEFORE `last_processed`.
/// The safe point is therefore the minimum of the two, minus the overlap —
/// get this wrong in either direction and you either leak memory or hand
/// whisper a window that starts mid-sentence.
///
/// Returns 0 when there is nothing worth reclaiming yet.
fn drainable_samples(
    samples_written: usize,
    last_processed: usize,
    overlap_samples: usize,
    threshold: usize,
) -> usize {
    let safe = samples_written.min(last_processed.saturating_sub(overlap_samples));
    if safe >= threshold {
        safe
    } else {
        0
    }
}

/// Coarse bucket for "how far into the meeting did this happen".
/// Categorical so telemetry never carries a raw timing.
fn bucket_elapsed_secs(secs: f64) -> &'static str {
    match secs {
        s if s < 30.0 => "lt_30",
        s if s < 120.0 => "30_120",
        s if s < 600.0 => "120_600",
        _ => "ge_600",
    }
}
/// `720416` -> `"00:12:00"`. The transcript is read by a person and by the
/// recap model, and neither counts milliseconds. Elapsed from the start of
/// the meeting, which is what the number has always been - this only changes
/// how it is printed.
///
/// Nothing parses the value back: every reader (notion.rs, the MCP index,
/// the recap prompt) strips the two leading `[...]` groups structurally, so
/// old files carrying the `ms` form keep working unchanged.
pub fn format_elapsed(ms: u128) -> String {
    let secs = ms / 1000;
    format!(
        "{:02}:{:02}:{:02}",
        secs / 3600,
        (secs / 60) % 60,
        secs % 60
    )
}

/// Share of one track's re-transcription that is transcription when speaker
/// labels are on; the diarizer takes the rest. Measured 2026-09-29 on a
/// 12-minute meeting: 86 s transcribing + 14 s diarizing the mic, 76 s + 19 s
/// the system track.
pub const TRANSCRIBE_SHARE_WITH_SPEAKERS: f64 = 0.85;

/// One progress figure for a whole re-transcription, 0-100. It used to be
/// per track, so the bar ran to 100 % on the mic and started again at 0 on
/// the system track, which reads as going backwards. `within` is how far
/// through track `track` we are, 0-1.
pub fn retranscribe_percent(track: usize, tracks: usize, within: f64) -> f64 {
    assert!(tracks > 0 && track < tracks, "track {track} of {tracks}");
    assert!(within.is_finite(), "within must be finite");
    let p = (track as f64 + within.clamp(0.0, 1.0)) / tracks as f64 * 100.0;
    assert!((0.0..=100.0).contains(&p), "percent {p}");
    p
}

#[cfg(test)]
mod live_transcript_rewrite {
    use super::replace_transcript;
    use std::io::Write as _;

    /// transcripts.txt is open for APPEND the whole meeting. On Windows that
    /// handle may not truncate: the first live-labelled stop failed with
    /// "Accesso negato (os error 5)" on 2026-09-29 and fell back to the full
    /// re-transcription.
    #[test]
    fn the_transcript_is_replaced_while_held_open_for_append() {
        let dir = std::env::temp_dir().join(format!("dimmy-tx-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("transcripts.txt");
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap();
        f.write_all(
            b"[00:00:01] [mic] live line that is much longer than the new one
",
        )
        .unwrap();
        replace_transcript(
            &mut f,
            &path,
            "[00:00:01] [Speaker 1] ciao
",
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "[00:00:01] [Speaker 1] ciao
"
        );
        drop(f);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod elapsed_format {
    use super::{format_elapsed, retranscribe_percent};

    #[test]
    fn retranscribe_progress_runs_once_across_both_tracks() {
        assert_eq!(retranscribe_percent(0, 2, 0.0), 0.0);
        assert_eq!(retranscribe_percent(0, 2, 1.0), 50.0);
        assert_eq!(retranscribe_percent(1, 2, 0.0), 50.0);
        assert_eq!(retranscribe_percent(1, 2, 1.0), 100.0);
        assert_eq!(retranscribe_percent(0, 1, 0.5), 50.0);
        let mut last = -1.0;
        for t in 0..2 {
            for i in 0..=10 {
                let p = retranscribe_percent(t, 2, i as f64 / 10.0);
                assert!(p >= last, "went backwards: {last} -> {p}");
                last = p;
            }
        }
        assert_eq!(
            retranscribe_percent(0, 2, 1.7),
            50.0,
            "clamped to the track"
        );
    }

    #[test]
    fn the_number_that_prompted_this() {
        // 720416 ms is what a user read in a transcript and could not use.
        assert_eq!(format_elapsed(720_416), "00:12:00");
    }

    #[test]
    fn zero_and_the_first_second() {
        assert_eq!(format_elapsed(0), "00:00:00");
        assert_eq!(format_elapsed(999), "00:00:00");
        assert_eq!(format_elapsed(1000), "00:00:01");
    }

    #[test]
    fn rolls_over_minutes_and_hours() {
        assert_eq!(format_elapsed(59_999), "00:00:59");
        assert_eq!(format_elapsed(60_000), "00:01:00");
        assert_eq!(format_elapsed(3_599_999), "00:59:59");
        assert_eq!(format_elapsed(3_600_000), "01:00:00");
    }

    #[test]
    fn a_long_meeting_keeps_two_digit_hours() {
        // 12 h 34 m 56 s. Meetings do not run this long, recordings do.
        assert_eq!(format_elapsed(45_296_000), "12:34:56");
    }

    #[test]
    fn every_output_is_the_same_width() {
        // The transcript is read as a column; ragged timestamps make it
        // unreadable, which is what the old {:>6} padding was for.
        for ms in [0u128, 1_000, 61_000, 3_601_000, 45_296_000] {
            assert_eq!(format_elapsed(ms).len(), 8, "{ms}");
        }
    }
}

/// Work handed from the capture worker to the transcription thread.
///
/// Owned data only: the capture worker copies the window out from under
/// the buffer lock and gives it away, so the transcription side never
/// touches a lock the audio callbacks are waiting on.
enum SttJob {
    Chunk {
        mic: Vec<f32>,
        system: Vec<f32>,
        elapsed_ms: u128,
        /// Track sample of the window's first sample, on the timeline of the
        /// files on disk (pauses excluded).
        track_start: usize,
        /// Recorded time for the usage stats: this window plus any whose
        /// job was dropped. Persisted by the transcription thread, which may
        /// block; the capture loop may not.
        stats_secs: f64,
    },
    /// A `[paused Ns]` marker, queued rather than written inline so it
    /// keeps its place in transcripts.txt relative to the chunks around it.
    Paused { elapsed_ms: u128, dur_ms: u128 },
}

/// How many chunk jobs may wait in the queue before the capture worker
/// starts dropping them.
///
/// This is the knob that decides what happens when the machine cannot
/// transcribe as fast as it records. It drops TRANSCRIPT, never audio:
/// the recording is already on disk and "Regenerate transcript" can redo
/// the whole thing afterwards from the file. Four jobs of a default 15 s
/// chunk at 48 kHz is roughly 24 MB of queued PCM — enough to absorb a
/// slow patch, small enough that a wedged transcriber cannot grow the
/// process without bound.
const STT_QUEUE_DEPTH: usize = 4;

/// Everything the transcription thread owns outright. Bundled so the
/// thread takes one argument instead of a dozen.
struct SttThreadCtx {
    stt: SttSnapshot,
    resolved_local_model: Option<std::path::PathBuf>,
    cloud_rt: Option<tokio::runtime::Runtime>,
    language: String,
    vad_trim: bool,
    mix_active: bool,
    mic_label: &'static str,
    device_sample_rate: u32,
    system_sample_rate: u32,
    dir_str: String,
    transcripts_file: std::fs::File,
    /// Shared so the capture worker can read the count even when the
    /// join times out on a wedged transcriber.
    chunk_count: Arc<std::sync::atomic::AtomicU32>,
    /// Set by the capture worker when a window never reaches this thread
    /// (queue full, or the final window capped): live speaker labels would
    /// have a hole, so the stop falls back to the full pass.
    windows_lost: Arc<AtomicBool>,
    /// Set by the capture worker the first time the queue is full: seconds
    /// into the meeting, plus one (0 = not behind). This thread tells the
    /// host, because the capture loop may not call into it.
    behind_at: Arc<AtomicU64>,
}

fn engine_label(stt: &SttSnapshot) -> &'static str {
    if stt.mode == "cloud" {
        "cloud"
    } else if stt.local_backend == "parakeet" {
        "parakeet"
    } else if stt.local_backend == "whistle" {
        "whistle"
    } else if stt.local_backend == "nemotron" {
        "nemotron"
    } else {
        "whisper"
    }
}

/// The once-per-meeting "transcription is behind" notice, sent from the
/// transcription thread after the capture worker raised `behind_at`.
fn report_behind(ctx: &SttThreadCtx, reported: &mut bool) {
    let at = ctx.behind_at.load(Ordering::SeqCst);
    if *reported || at == 0 {
        return;
    }
    *reported = true;
    let secs = at - 1;
    let engine = engine_label(&ctx.stt);
    crate::telemetry::track(crate::telemetry::Event::MeetingTranscriptionBehind {
        engine,
        elapsed_bucket: bucket_elapsed_secs(secs as f64),
    });
    crate::ffi::emit_event(
        "meeting_transcription_behind",
        &serde_json::json!({ "engine": engine, "elapsed_secs": secs }).to_string(),
    );
}

/// Nemotron's live meeting transcription: one stream per track for the
/// whole meeting, fed the new part of every window, writing a line per
/// speaker turn the moment the engine closes it. Runs on the transcription
/// thread like every other engine; nothing here touches capture.
///
/// The system track carries the diarizer (who is speaking among the others).
/// On a GPU the mic carries one too, for several people in the room: it reads
/// `mic` until a second voice appears, then `Mic speaker N`. If the load is too
/// much the mic's diarizer goes first; if the system's has to go too, the stop's
/// speaker pass labels the turns instead.
struct NemoTracks {
    mic: Option<crate::nemotron::MeetingTrack>,
    system: Option<crate::nemotron::MeetingTrack>,
    /// Set when the mic of a call carries a diarizer.
    mic_labels: Option<crate::nemotron::MicLabels>,
    load: SpeakerLoad,
    gpu_watch: Option<GpuWatch>,
}

/// Tells the host once per meeting when the GPU is held back. Two readings in a
/// row, because one can catch a passing moment.
struct GpuWatch {
    last_check: Instant,
    slowed_readings: u32,
    told: bool,
}

impl GpuWatch {
    const EVERY: Duration = Duration::from_secs(30);

    fn observe(&mut self, reading: &crate::hardware::NvidiaReading) -> bool {
        if self.told {
            return false;
        }
        self.slowed_readings = if reading.slowed() {
            self.slowed_readings + 1
        } else {
            0
        };
        self.told = self.slowed_readings >= 2;
        self.told
    }
}

fn emit_gpu_limited() {
    crate::log("[Meeting] the GPU is held back by a power limit");
    crate::ffi::emit_event("nemotron_gpu_limited", "{}");
}

/// Seconds of compute per second of window, smoothed. Dropping the live
/// speakers is final for the meeting and costs a full pass afterwards.
///
/// A CPU drops them early: they are most of its work, and text that lags costs
/// more than labels. On a GPU they cost almost nothing, since the one model
/// runs the diarizer on every stream anyway, and a passing peak must not take
/// them: one at 0.95 cost a 51-minute meeting its speakers with the GPU at 30%
/// for the 45 minutes after it (2026-10-30). There, only a load past 1 that
/// lasts, which is the queue really filling, counts.
struct SpeakerLoad {
    value: f64,
    keep: f64,
    limit: f64,
}

impl SpeakerLoad {
    fn for_engine(gpu: bool) -> Self {
        // About ten seconds of memory on a CPU, fifty on a GPU, at half-second
        // windows, from zero: the first heavy window is nothing.
        let (keep, limit) = if gpu { (0.99, 1.0) } else { (0.95, 0.9) };
        Self {
            value: 0.0,
            keep,
            limit,
        }
    }

    fn observe(&mut self, ratio: f64) {
        assert!(ratio.is_finite() && ratio >= 0.0, "load ratio {ratio}");
        self.value = self.keep * self.value + (1.0 - self.keep) * ratio;
    }

    fn overloaded(&self) -> bool {
        self.value > self.limit
    }

    /// One diarizer just went: what is left starts from a clean reading.
    fn reset(&mut self) {
        self.value = 0.0;
    }
}

/// Past this the pass after a Nemotron meeting does not start by itself: it
/// transcribes every track again (a 51-minute meeting, 15 minutes or more at
/// 100% GPU), and the text is already there. "Regenerate transcript" runs it.
const NEMOTRON_AUTO_PASS_MAX_SECS: f64 = 300.0;

/// Whether the host should run the speaker pass right after this meeting.
pub fn speaker_pass_after_stop(labeled: bool, backend: &str, duration_secs: f64) -> bool {
    !labeled && (backend != "nemotron" || duration_secs <= NEMOTRON_AUTO_PASS_MAX_SECS)
}

/// The diarizer needs a recognizer of its own, and with little memory left it
/// is refused. Text without speakers still shares the one already loaded:
/// losing the speakers is right, losing everything the others said is not
/// (5-6 GB free: 3 lines instead of 10, the system track gone).
fn with_or_without_speakers<T>(speakers: bool, open: impl Fn(bool) -> Option<T>) -> Option<T> {
    open(speakers).or_else(|| if speakers { open(false) } else { None })
}

impl NemoTracks {
    /// `Err` when neither track opened: no window will ever produce text.
    fn open(ctx: &SttThreadCtx) -> Result<Self, crate::transcriber_health::Reason> {
        let keywords = crate::ffi::dictionary_keywords();
        let last_error = std::cell::RefCell::new(None::<String>);
        let open = |rate: u32, speakers: bool| {
            with_or_without_speakers(speakers, |speakers| {
                crate::nemotron::MeetingTrack::open(rate, &ctx.language, &keywords, speakers)
                    .map_err(|e| {
                        crate::log(&format!("[Meeting] nemotron track unavailable: {e}"));
                        *last_error.borrow_mut() = Some(e.to_string());
                    })
                    .ok()
            })
        };
        // People in one room have only the mic: it carries the speakers then.
        // On a call a GPU also numbers the voices at the mic. A CPU recognizer
        // pays for the diarizer on every stream and has no headroom for two.
        let mic_speakers = ctx.stt.speaker_labels
            && (!ctx.mix_active
                || crate::nemotron::default_spec(false).is_some_and(|s| s.gpu.is_some()));
        let mut mic = open(ctx.device_sample_rate, mic_speakers);
        if ctx.mix_active {
            // The GPU check can still refuse the model and fall back to the CPU.
            if let Some(t) = mic.as_mut().filter(|t| t.has_speakers() && !t.on_gpu()) {
                if let Err(e) = t.drop_speakers() {
                    crate::log(&format!("[Meeting] nemotron mic: {e}"));
                }
            }
        }
        let mic_labels = (ctx.mix_active && mic.as_ref().is_some_and(|t| t.has_speakers()))
            .then(crate::nemotron::MicLabels::default);
        let system = if ctx.mix_active {
            open(ctx.system_sample_rate, ctx.stt.speaker_labels)
        } else {
            None
        };
        crate::log(&format!(
            "[Meeting] nemotron live: mic={} system={} speakers={} mic_speakers={}",
            mic.is_some(),
            system.is_some(),
            system.as_ref().is_some_and(|s| s.has_speakers()),
            mic.as_ref().is_some_and(|t| t.has_speakers())
        ));
        // No track means no live text at all. The caller tells the host
        // the real reason (2026-11-09: this used to say "behind").
        if mic.is_none() && system.is_none() {
            let message = last_error.borrow().clone().unwrap_or_default();
            return Err(crate::transcriber_health::Reason::classify(&message));
        }
        let gpu = [&mic, &system].into_iter().flatten().any(|t| t.on_gpu());
        // Before the meeting has anything to lose: the limit reads low even
        // with the GPU idle, where the clock and the use say nothing yet.
        let limit_low = gpu
            && crate::hardware::read_nvidia().is_some_and(|r| {
                crate::log(&format!(
                    "[Meeting] GPU limit {:?} W of {:?} W default",
                    r.limit_w, r.default_limit_w
                ));
                r.limit_is_low()
            });
        if limit_low {
            emit_gpu_limited();
        }
        Ok(Self {
            mic,
            system,
            mic_labels,
            load: SpeakerLoad::for_engine(gpu),
            gpu_watch: gpu.then(|| GpuWatch {
                last_check: Instant::now(),
                slowed_readings: 0,
                told: limit_low,
            }),
        })
    }

    /// Feed one window of both tracks; returns the words written and, when
    /// no track took the window, why.
    fn feed(
        &mut self,
        sink: &mut LineSink<'_>,
        mic: &[f32],
        system: &[f32],
        track_start: usize,
    ) -> (usize, Option<crate::transcriber_health::Reason>) {
        let started = Instant::now();
        let mic_label = sink.mic_label;
        let mut words = 0;
        let mut fed_any = false;
        let mut failure = None;
        let mut fresh_secs = 0.0f64;
        for (track, label, window) in [
            (self.mic.as_mut(), mic_label, mic),
            (self.system.as_mut(), "system", system),
        ] {
            let Some(t) = track else { continue };
            match t.feed(window, track_start) {
                Ok(fed) => {
                    fed_any = true;
                    fresh_secs = fresh_secs.max(fed.fresh_secs);
                    let labels = self.mic_labels.as_mut().filter(|_| label != "system");
                    words += sink.write(label, &fed.lines, labels);
                    if let Some(text) = fed.partial {
                        sink.partial(label, &text);
                    }
                }
                Err(e) => {
                    crate::log(&format!("[Meeting] nemotron {label}: {e}"));
                    failure = Some(crate::transcriber_health::Reason::classify(&e.to_string()));
                }
            }
        }
        if fresh_secs > 0.0 {
            self.load
                .observe(started.elapsed().as_secs_f64() / fresh_secs);
        }
        if let Some(watch) = self.gpu_watch.as_mut() {
            if !watch.told && watch.last_check.elapsed() >= GpuWatch::EVERY {
                watch.last_check = Instant::now();
                if crate::hardware::read_nvidia().is_some_and(|r| watch.observe(&r)) {
                    emit_gpu_limited();
                }
            }
        }
        if self.load.overloaded() {
            // The mic first: the call's speakers are worth more.
            for (track, label) in [
                (self.mic.as_mut(), mic_label),
                (self.system.as_mut(), "system"),
            ] {
                let Some(t) = track.filter(|t| t.has_speakers()) else {
                    continue;
                };
                crate::log(&format!(
                    "[Meeting] live speakers on {label} cannot keep up (load {:.2}); dropped for the rest of the meeting",
                    self.load.value
                ));
                let labels = self.mic_labels.as_mut().filter(|_| label != "system");
                let on_call_mic = labels.is_some();
                match t.drop_speakers() {
                    Ok(lines) => words += sink.write(label, &lines, labels),
                    Err(e) => crate::log(&format!("[Meeting] nemotron {label}: {e}")),
                }
                // The call mic has no pass to wait for: it goes back to `mic`.
                if !on_call_mic {
                    crate::ffi::emit_event(
                        "meeting_speakers_deferred",
                        &serde_json::json!({ "dir": sink.dir }).to_string(),
                    );
                }
                self.load.reset();
                break;
            }
        }
        (words, failure.filter(|_| !fed_any))
    }

    /// Flush both tracks. Returns true when the live labels covered the
    /// whole meeting and `speakers.json` was written from them: the stop
    /// then skips the speaker pass, as it does for diarize.rs's live labels.
    fn finish(self, sink: &mut LineSink<'_>, wanted: bool, windows_lost: bool) -> bool {
        let mic_label = sink.mic_label;
        crate::log(&format!(
            "[Meeting] nemotron load at stop {:.2}",
            self.load.value
        ));
        let mut mic_labels = self.mic_labels;
        let mut speakers = Vec::new();
        let mut labelled = false;
        let mut complete = true;
        for (track, label) in [(self.mic, mic_label), (self.system, "system")] {
            let Some(t) = track else { continue };
            let had_speakers = t.has_speakers() || label == "system";
            match t.finish() {
                Ok((lines, spoken)) => {
                    let labels = mic_labels.as_mut().filter(|_| label != "system");
                    let on_call_mic = labels.is_some();
                    sink.write(label, &lines, labels);
                    sink.partial(label, "");
                    if on_call_mic {
                        let labels = mic_labels.as_ref().expect("the call mic has labels");
                        let plan = crate::nemotron::mic_call_plan(labels, label, &spoken);
                        sink.relabel(&plan.relabel);
                        speakers.extend(plan.speakers);
                    } else if spoken.covered {
                        labelled = true;
                        speakers.extend(crate::nemotron::speaker_list(label, &spoken.segments));
                    } else if had_speakers {
                        complete = false;
                    } else {
                        // The mic on a call: no pass after the meeting will
                        // add its lane when the system track covers the rest.
                        speakers.extend(crate::nemotron::track_lane(label, &spoken.voiced));
                    }
                }
                Err(e) => {
                    complete = false;
                    crate::log(&format!("[Meeting] nemotron {label} flush: {e}"));
                }
            }
        }
        // Each track writes a line when it closes the sentence, so the tracks
        // interleave by when the engine finished, not by when it was said.
        sink.rewrite(|text| in_time_order(&text));
        if !(wanted && labelled && complete && !windows_lost) {
            return false;
        }
        // Same order as label_bands: the call first, the mic lane under it.
        speakers.sort_by_key(|s| s.band != "system");
        match crate::diarize::save_speakers(std::path::Path::new(sink.dir), &speakers) {
            Ok(()) => {
                crate::log(&format!(
                    "[Meeting] nemotron live speakers cover the meeting: {} speaker(s), no second pass",
                    speakers.len()
                ));
                true
            }
            Err(e) => {
                crate::log(&format!("[Meeting] nemotron speakers.json not saved: {e}"));
                false
            }
        }
    }
}

/// Sort transcript lines by their leading `[HH:MM:SS]`. Stable, and a line
/// without a time stays with the one before it.
fn in_time_order(text: &str) -> String {
    fn seconds(line: &str) -> Option<u64> {
        let (h, rest) = line.strip_prefix('[')?.split_once(':')?;
        let (m, rest) = rest.split_once(':')?;
        let (s, _) = rest.split_once(']')?;
        Some(h.parse::<u64>().ok()? * 3600 + m.parse::<u64>().ok()? * 60 + s.parse::<u64>().ok()?)
    }
    let mut last = 0;
    let mut lines: Vec<(u64, &str)> = text
        .lines()
        .map(|line| {
            last = seconds(line).unwrap_or(last);
            (last, line)
        })
        .collect();
    lines.sort_by_key(|l| l.0);
    let mut out = String::with_capacity(text.len() + 1);
    for (_, line) in lines {
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// The parts of the transcription context a line writer touches, borrowed
/// field by field so the per-window closures can keep theirs.
struct LineSink<'a> {
    file: &'a mut std::fs::File,
    chunk_count: &'a std::sync::atomic::AtomicU32,
    dir: &'a str,
    mic_label: &'static str,
}

impl LineSink<'_> {
    /// The sentence still being said on a track, for the live view. An empty
    /// text clears it: the utterance closed and arrives as a line.
    fn partial(&self, track_label: &str, text: &str) {
        let payload = serde_json::json!({
            "dir": self.dir,
            "track": track_label,
            "text": text,
        })
        .to_string();
        crate::ffi::emit_event("meeting_partial", &payload);
    }

    /// Append Nemotron lines to transcripts.txt and tell the hosts, in the
    /// format every other engine writes (`[HH:MM:SS] [speaker] text`). The
    /// time is the turn's first word, on the track's timeline. Returns the
    /// words written.
    fn write(
        &mut self,
        track_label: &str,
        lines: &[crate::nemotron::Line],
        mut mic_labels: Option<&mut crate::nemotron::MicLabels>,
    ) -> usize {
        use std::io::Write as _;
        let mut words = 0;
        for l in lines {
            let text = l.text.trim();
            if text.is_empty() {
                continue;
            }
            let speaker = match (l.speaker, mic_labels.as_deref_mut()) {
                (Some(n), Some(labels)) => labels.label(n),
                (Some(n), None) => format!("Speaker {n}"),
                (None, _) => track_label.to_string(),
            };
            let elapsed_ms = (l.start.max(0.0) * 1000.0) as u128;
            let line = format!("[{}] [{}] {}\n", format_elapsed(elapsed_ms), speaker, text);
            let _ = self.file.write_all(line.as_bytes());
            let _ = self.file.flush();
            let count = self
                .chunk_count
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                + 1;
            let payload = serde_json::json!({
                "dir": self.dir,
                "speaker": speaker,
                "elapsed_ms": elapsed_ms as u64,
                "chunk_count": count,
                "line": line,
            })
            .to_string();
            crate::ffi::emit_event("meeting_chunk", &payload);
            words += text.split_whitespace().count();
        }
        words
    }

    /// Rewrite transcripts.txt at stop. On failure it stays as it is: readable,
    /// and the audio is untouched.
    fn rewrite(&mut self, change: impl FnOnce(String) -> String) {
        let path = std::path::Path::new(self.dir).join("transcripts.txt");
        let done = std::fs::read_to_string(&path)
            .and_then(|text| replace_transcript(self.file, &path, &change(text)));
        if let Err(e) = done {
            crate::log(&format!("[Meeting] transcript not rewritten: {e}"));
        }
    }

    fn relabel(&mut self, pairs: &[(String, String)]) {
        if pairs.is_empty() {
            return;
        }
        self.rewrite(|mut text| {
            for (old, new) in pairs {
                text = crate::diarize::relabel_lines(&text, old, new);
            }
            text
        });
    }
}

/// What the transcription thread hands back at stop.
struct SttOutcome {
    /// Per-speaker accumulators, used only when transcripts.txt cannot be
    /// read back.
    fallback: String,
    speakers_labeled: bool,
    /// The `transcript` object of `meta.json` (TranscriberHealth::to_meta).
    transcript: serde_json::Value,
}

/// Transcription thread: receives windows, runs STT, appends to
/// transcripts.txt, emits `meeting_chunk`.
///
/// Everything slow, everything that can wedge, and everything that calls
/// back into the host lives HERE — deliberately, because none of it may
/// ever stand between captured audio and the disk. See the module-level
/// note on `worker_loop`. Exits when the sender is dropped and the queue
/// has drained.
/// Returns the per-speaker accumulators joined as a fallback transcript,
/// used only when transcripts.txt cannot be read back at stop.
/// A meeting window that failed to transcribe. Transcription thread only:
/// never call this from `worker_loop`.
fn report_chunk_error(engine: &'static str, message: &str) {
    crate::telemetry::report(
        crate::telemetry::Subsystem::Meeting,
        crate::telemetry::sanitize::error_category(message, None),
        engine,
        message,
    );
}

fn stt_thread_loop(rx: std::sync::mpsc::Receiver<SttJob>, mut ctx: SttThreadCtx) -> SttOutcome {
    use std::io::Write as _;

    let mut mic_accum = String::new();
    let mut system_accum = String::new();

    let engine = engine_label(&ctx.stt);
    let mut health = crate::transcriber_health::TranscriberHealth::new();
    let nemotron = ctx.stt.mode == "local" && ctx.stt.local_backend == "nemotron";
    // The user's choice of engine stands: when Nemotron cannot start, the
    // meeting is told why and nothing else runs in its place (2026-11-09).
    let mut nemo = None;
    if nemotron {
        match NemoTracks::open(&ctx) {
            Ok(n) => nemo = Some(n),
            Err(reason) => {
                let notice = health.refused(reason);
                announce_health(&ctx, engine, notice, 0);
            }
        }
    }
    let mut live = if ctx.stt.speaker_labels && ctx.stt.mode == "local" && !nemotron {
        match crate::diarize::LiveSpeakers::start() {
            Ok(l) => Some(l),
            Err(e) => {
                crate::log(&format!("[Meeting] live speaker labels unavailable: {e}"));
                None
            }
        }
    } else {
        None
    };
    let want_words = live.is_some();

    // Helper: downsample a slice (if needed) and run STT through
    // whichever backend the user has configured. The caller MUST
    // pass the source rate of THE SPECIFIC slice — mic chunks
    // come at device_sample_rate, system chunks at system_sample_rate
    // (different in BT-HFP-mic + speakers-A2DP-loopback setups).
    // Mixing them up = sending 48k-sampled data with a 16k WAV
    // header to the cloud STT, which Gemini returns as empty
    // because the speech is 3x compressed and unintelligible.
    // Returns the text and, when live speaker labels are on and the engine
    // has them, the word timestamps (seconds from the window start). The
    // silence gate keeps or drops a window WHOLE, so the times stay aligned.
    use crate::transcriber_health::Reason;
    type Transcribed = (String, Option<Vec<crate::diarize::Word>>, Option<Reason>);
    let failed =
        |message: &str| -> Transcribed { (String::new(), None, Some(Reason::classify(message))) };
    let transcribe = |slice: Vec<f32>, source_sr: u32| -> Transcribed {
        if slice.is_empty() {
            return (String::new(), None, None);
        }
        // Silence trim before the model sees the window. An idle
        // chunk collapses to empty here and never reaches whisper,
        // which is what stops the phantom "grazie" on the mic track.
        let slice = if ctx.vad_trim {
            crate::preprocess::process_chunk_vad_only(&slice, source_sr)
        } else {
            slice
        };
        if slice.is_empty() {
            return (String::new(), None, None);
        }
        let pcm_16k = if source_sr == 16_000 {
            slice
        } else {
            crate::preprocess::downsample_to_16k(&slice, source_sr)
        };
        if pcm_16k.is_empty() {
            return (String::new(), None, None);
        }
        if ctx.stt.mode == "cloud" {
            let wav = pcm16k_to_wav_bytes(&pcm_16k);
            match (&ctx.cloud_rt, &ctx.stt.api_key) {
                (Some(rt), Some(key)) => {
                    // First call only: dump url/model/key-present
                    // so 404s and auth bugs are debuggable.
                    static LOGGED: std::sync::Once = std::sync::Once::new();
                    LOGGED.call_once(|| {
                        let key_tail = if key.len() > 4 {
                            &key[key.len() - 4..]
                        } else {
                            "?"
                        };
                        crate::log(&format!(
                            "[Meeting] cloud STT: POST {} model={} lang={} key_suffix=...{} wav_bytes={}",
                            ctx.stt.api_url, ctx.stt.api_model, ctx.language, key_tail, wav.len()
                        ));
                    });
                    let result = rt.block_on(async {
                        crate::transcribe::transcribe_audio(
                            &ctx.stt.api_url,
                            &ctx.stt.api_model,
                            key,
                            &wav,
                            &ctx.language,
                            &ctx.stt.prompt,
                        )
                        .await
                    });
                    match result {
                        Ok(t) => (t, None, None),
                        Err(e) => {
                            crate::log(&format!("[Meeting] cloud STT error: {}", e));
                            report_chunk_error("cloud", &e.to_string());
                            failed(&e.to_string())
                        }
                    }
                }
                _ => {
                    crate::log("[Meeting] cloud STT unavailable: missing key or runtime");
                    failed("missing key or runtime")
                }
            }
        } else if ctx.stt.local_backend == "parakeet" {
            // Parakeet TDT v3 — same path the dictation chunked
            // worker uses. The 3 ONNX sessions live in a global
            // OnceLock cache so each call only pays mel/encoder/
            // decoder inference, not model load. No .bin file
            // needed — the bundle ships separately.
            // Same decode either way: `transcribe` is this call's text.
            if want_words {
                match crate::parakeet::transcribe_with_word_timestamps(&pcm_16k) {
                    Ok((t, ts)) => (t, Some(crate::diarize::parakeet_words(&ts, 0.0)), None),
                    Err(e) => {
                        crate::log(&format!("[Meeting] parakeet error: {}", e));
                        report_chunk_error("parakeet", &e.to_string());
                        failed(&e.to_string())
                    }
                }
            } else {
                match crate::parakeet::transcribe(&pcm_16k) {
                    Ok(t) => (t, None, None),
                    Err(e) => {
                        crate::log(&format!("[Meeting] parakeet error: {}", e));
                        report_chunk_error("parakeet", &e.to_string());
                        failed(&e.to_string())
                    }
                }
            }
        } else if ctx.stt.local_backend == "whistle" {
            match crate::whistle::transcribe_words(&pcm_16k, &ctx.language, &[]) {
                Ok((t, words)) => (
                    t,
                    want_words.then(|| crate::transcribe::whistle_words(words, 0.0)),
                    None,
                ),
                Err(e) => {
                    crate::log(&format!("[Meeting] whistle error: {}", e));
                    report_chunk_error("whistle", &e.to_string());
                    failed(&e.to_string())
                }
            }
        } else {
            // Default = whisper. Routes through the cached
            // WhisperContext via local_stt::transcribe_local.
            match &ctx.resolved_local_model {
                Some(model_path) if want_words => {
                    match crate::local_stt::transcribe_local_words(
                        model_path,
                        &pcm_16k,
                        &ctx.language,
                        &ctx.stt.prompt,
                    ) {
                        Ok((t, words)) => (t, Some(words), None),
                        Err(e) => {
                            crate::log(&format!("[Meeting] whisper error: {}", e));
                            report_chunk_error("whisper", &e.to_string());
                            failed(&e.to_string())
                        }
                    }
                }
                Some(model_path) => {
                    match crate::local_stt::transcribe_local(
                        model_path,
                        &pcm_16k,
                        &ctx.language,
                        &ctx.stt.prompt,
                    ) {
                        Ok(t) => (t, None, None),
                        Err(e) => {
                            crate::log(&format!("[Meeting] whisper error: {}", e));
                            report_chunk_error("whisper", &e.to_string());
                            failed(&e.to_string())
                        }
                    }
                }
                None => {
                    crate::log("[Meeting] local STT skipped: no usable .bin model");
                    failed("no usable model")
                }
            }
        }
    };

    let mut behind_reported = false;
    while let Ok(job) = rx.recv() {
        report_behind(&ctx, &mut behind_reported);
        let (mic_slice, system_slice, elapsed_ms, track_start, stats_secs) = match job {
            SttJob::Paused { elapsed_ms, dur_ms } => {
                let line = format!(
                    "[{}] [paused] (resumed after {})\n",
                    format_elapsed(elapsed_ms),
                    format_elapsed(dur_ms)
                );
                let _ = ctx.transcripts_file.write_all(line.as_bytes());
                let _ = ctx.transcripts_file.flush();
                continue;
            }
            SttJob::Chunk {
                mic,
                system,
                elapsed_ms,
                track_start,
                stats_secs,
            } => (mic, system, elapsed_ms, track_start, stats_secs),
        };

        if nemotron {
            let Some(n) = nemo.as_mut() else {
                // Refused at open and already told: the audio is on disk,
                // "Regenerate transcript" redoes it once memory is free.
                continue;
            };
            let mut sink = LineSink {
                file: &mut ctx.transcripts_file,
                chunk_count: &ctx.chunk_count,
                dir: &ctx.dir_str,
                mic_label: ctx.mic_label,
            };
            let (words, failure) = n.feed(&mut sink, &mic_slice, &system_slice, track_start);
            let window = match failure {
                _ if words > 0 => crate::transcriber_health::Window::Text,
                Some(r) => crate::transcriber_health::Window::Failed(r),
                None => crate::transcriber_health::Window::Silent,
            };
            let notice = health.observe(window);
            announce_health(&ctx, engine, notice, elapsed_ms as u64 / 1000);
            if words > 0 || stats_secs > 0.0 {
                let _ = crate::ffi::dimmy_update_stats(words as std::os::raw::c_int, stats_secs);
            }
            continue;
        }

        let mic_audio = live.as_ref().map(|_| mic_slice.clone());
        let (mic_text, mic_words, mic_failure) = transcribe(mic_slice, ctx.device_sample_rate);
        let system_audio = live
            .as_ref()
            .filter(|_| ctx.mix_active)
            .map(|_| system_slice.clone());
        let (system_text, system_words, system_failure) = if ctx.mix_active {
            transcribe(system_slice, ctx.system_sample_rate)
        } else {
            (String::new(), None, None)
        };
        let window = if !mic_text.trim().is_empty() || !system_text.trim().is_empty() {
            crate::transcriber_health::Window::Text
        } else if let Some(r) = mic_failure.or(system_failure) {
            crate::transcriber_health::Window::Failed(r)
        } else {
            crate::transcriber_health::Window::Silent
        };
        let notice = health.observe(window);
        announce_health(&ctx, engine, notice, elapsed_ms as u64 / 1000);

        // Append helper: dedup vs the per-speaker accumulator,
        // append the delta to the speaker's accumulator, emit a
        // labeled line into transcripts.txt, AND fire a
        // `meeting_chunk` event so host UIs can refresh their
        // live transcript view without polling the on-disk file.
        let mut emit = |speaker: &str, text: &str, accum: &mut String| -> String {
            if text.trim().is_empty() {
                return String::new();
            }
            let delta = crate::chunked_stt::dedup_last_3_words(accum, text);
            if delta.is_empty() {
                return String::new();
            }
            if !accum.is_empty() && !accum.ends_with(' ') {
                accum.push(' ');
            }
            accum.push_str(&delta);
            let count = ctx
                .chunk_count
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                + 1;
            let line = format!("[{}] [{}] {}\n", format_elapsed(elapsed_ms), speaker, delta);
            let _ = ctx.transcripts_file.write_all(line.as_bytes());
            let _ = ctx.transcripts_file.flush();

            // Push event to host UIs. Payload mirrors the line
            // we just wrote so consumers can either re-render
            // from transcripts.txt at open + tail this event, or
            // build their own rolling buffer from `line` deltas.
            let payload = serde_json::json!({
                "dir": ctx.dir_str,
                "speaker": speaker,
                "elapsed_ms": elapsed_ms as u64,
                "chunk_count": count,
                "line": line,
            })
            .to_string();
            crate::ffi::emit_event("meeting_chunk", &payload);
            delta
        };

        let mic_line = emit(ctx.mic_label, &mic_text, &mut mic_accum);
        let system_line = if ctx.mix_active {
            emit("system", &system_text, &mut system_accum)
        } else {
            String::new()
        };
        if let Some(l) = live.as_mut() {
            if let Some(a) = &mic_audio {
                l.feed(
                    ctx.mic_label,
                    track_start,
                    ctx.device_sample_rate,
                    a,
                    &mic_line,
                    mic_words,
                );
            }
            if let Some(a) = &system_audio {
                l.feed(
                    "system",
                    track_start,
                    ctx.system_sample_rate,
                    a,
                    &system_line,
                    system_words,
                );
            }
            if l.broken().is_some() {
                // Frees the models; the stop re-transcribes as before.
                live = None;
            }
        }

        // Stats: this chunk contributed transcribed words. Mirrors the
        // bookkeeping `dimmy_stop_recording` does for pill dictation so
        // the Settings → Stats card reflects meeting usage too. Words
        // are approximated from the FULL chunk text (not the post-dedup
        // delta) — the overlap dedup removes 1-3 words per chunk-pair,
        // ~1-3% over-count, well inside "approximate counter" budget.
        let chunk_words = (mic_text.split_whitespace().count()
            + system_text.split_whitespace().count())
            as std::os::raw::c_int;
        if chunk_words > 0 || stats_secs > 0.0 {
            let _ = crate::ffi::dimmy_update_stats(chunk_words, stats_secs);
        }
    }

    let nemo_labeled = match nemo.take() {
        Some(n) => {
            let wanted = ctx.stt.speaker_labels;
            let lost = ctx.windows_lost.load(Ordering::SeqCst);
            n.finish(
                &mut LineSink {
                    file: &mut ctx.transcripts_file,
                    chunk_count: &ctx.chunk_count,
                    dir: &ctx.dir_str,
                    mic_label: ctx.mic_label,
                },
                wanted,
                lost,
            )
        }
        None => false,
    };

    let speakers_labeled = nemo_labeled
        || match live {
            Some(mut l) => {
                if ctx.windows_lost.load(Ordering::SeqCst) {
                    l.mark_broken("some audio never reached the transcriber");
                }
                write_live_speakers(&mut ctx, l)
            }
            None => false,
        };

    let mut fallback = String::new();
    if !mic_accum.trim().is_empty() {
        fallback.push_str(&format!(
            "[{}] {}
",
            ctx.mic_label, mic_accum
        ));
    }
    if !system_accum.trim().is_empty() {
        fallback.push_str(&format!(
            "[system] {}
",
            system_accum
        ));
    }
    if ctx.chunk_count.load(Ordering::Relaxed) > 0 {
        health.finished_with_text();
    }
    crate::log(&format!(
        "[Meeting] transcript {}: {} window(s) with text, {} silent, {} failed",
        health.status().code(),
        health.windows_text,
        health.windows_silent,
        health.windows_failed
    ));
    SttOutcome {
        fallback,
        speakers_labeled,
        transcript: health.to_meta(engine),
    }
}

/// Tell the host when the transcriber stops or starts producing text again.
/// Transcription thread only (THE AUDIO RULE).
fn announce_health(
    ctx: &SttThreadCtx,
    engine: &'static str,
    notice: Option<crate::transcriber_health::Notice>,
    elapsed_secs: u64,
) {
    use crate::transcriber_health::Notice;
    match notice {
        None => {}
        Some(Notice::Unavailable(reason)) => {
            crate::log(&format!(
                "[Meeting] transcription unavailable ({engine}): {} at {elapsed_secs}s; the audio keeps recording",
                reason.code()
            ));
            crate::telemetry::track(crate::telemetry::Event::MeetingTranscriptionUnavailable {
                engine,
                reason: reason.code(),
            });
            crate::ffi::emit_event(
                "meeting_transcription_unavailable",
                &transcription_unavailable_payload(&ctx.dir_str, engine, reason, elapsed_secs),
            );
        }
        Some(Notice::Recovered) => {
            crate::log(&format!("[Meeting] transcription recovered ({engine})"));
            crate::ffi::emit_event(
                "meeting_transcription_recovered",
                &serde_json::json!({ "dir": ctx.dir_str, "engine": engine }).to_string(),
            );
        }
    }
}

fn transcription_unavailable_payload(
    dir: &str,
    engine: &str,
    reason: crate::transcriber_health::Reason,
    elapsed_secs: u64,
) -> String {
    serde_json::json!({
        "dir": dir,
        "engine": engine,
        "reason": reason.code(),
        "elapsed_secs": elapsed_secs,
    })
    .to_string()
}

/// Overwrite transcripts.txt while this thread still holds it open for
/// appending. That handle cannot truncate on Windows (os error 5), so the
/// rewrite goes through a handle of its own; the append handle is flushed
/// first so nothing it buffered lands after the new text.
fn replace_transcript(
    open: &mut std::fs::File,
    path: &std::path::Path,
    text: &str,
) -> std::io::Result<()> {
    use std::io::Write as _;
    open.flush()?;
    std::fs::write(path, text.as_bytes())?;
    assert_eq!(
        std::fs::metadata(path)?.len(),
        text.len() as u64,
        "transcript rewrite must leave exactly the new text"
    );
    Ok(())
}

/// Replace the live transcript with the speaker-labelled one, in the format
/// "Regenerate transcript" writes. On any failure the live transcript stays
/// as it is and the stop runs the full pass, exactly as before live labels.
fn write_live_speakers(ctx: &mut SttThreadCtx, live: crate::diarize::LiveSpeakers) -> bool {
    let t0 = Instant::now();
    let bands = match live.finish() {
        Ok(b) => b,
        Err(e) => {
            crate::log(&format!("[Meeting] live speaker labels not used: {e}"));
            return false;
        }
    };
    let (lines, speakers) = crate::diarize::label_bands(bands, &[]);
    if lines.is_empty() {
        return false;
    }
    let mut out = String::new();
    for (ms, label, text) in &lines {
        out.push_str(&format!("[{}] [{}] {}\n", format_elapsed(*ms), label, text));
    }
    let dir = std::path::Path::new(&ctx.dir_str);
    let written = replace_transcript(
        &mut ctx.transcripts_file,
        &dir.join("transcripts.txt"),
        &out,
    )
    .and_then(|_| crate::diarize::save_speakers(dir, &speakers));
    if let Err(e) = written {
        crate::log(&format!("[Meeting] live speaker labels not saved: {e}"));
        return false;
    }
    crate::log(&format!(
        "[Meeting] live speaker labels: {} lines, {} speaker(s), last chunk in {:.1} s",
        lines.len(),
        speakers.len(),
        t0.elapsed().as_secs_f64()
    ));
    true
}

/// Capture worker: drains the audio buffers to disk and hands windows to
/// the transcription thread.
///
/// # The one rule
///
/// **Nothing may stand between captured audio and the disk.** Transcription,
/// host callbacks, model loads and network calls all live on the STT thread
/// (`stt_thread_loop`); this loop only reads the shared buffer, writes the
/// three track sinks, and moves its cursor. If the transcriber wedges, falls
/// behind, or dies, the recording keeps landing on disk at full fidelity.
///
/// Before 2026-09-03 the two were the same thread. A real 34-minute meeting
/// produced an 11-minute file: the loop stalled for 22 minutes after a chunk
/// (the stall was NOT inside whisper — no `whisper_full` was logged in that
/// window — which is precisely why the fix cannot be "make STT faster"), the
/// audio piled up in RAM, stop timed out at its 120 s join, and the buffer
/// was gone by the time the loop came back. 23 minutes of a real
/// conversation, unrecoverable.
#[allow(clippy::too_many_arguments)]
fn worker_loop(
    audio_buffer: Arc<Mutex<Vec<f32>>>,
    audio_buffer_secondary: Arc<Mutex<Vec<f32>>>,
    device_sample_rate: u32,
    system_sample_rate: u32,
    source: crate::audio::AudioSource,
    stt: SttSnapshot,
    dir: PathBuf,
    id: String,
    cancel: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    claim: u64,
) -> MeetingResult {
    let chunk_secs = if stt.mode == "local" && stt.local_backend == "nemotron" {
        NEMOTRON_WINDOW_SECS
    } else {
        stt.chunk_secs
            .map(|s| s.clamp(5.0, 60.0))
            .unwrap_or(DEFAULT_CHUNK_SECS)
    };
    let chunk_samples = (chunk_secs * device_sample_rate as f32) as usize;
    let overlap_samples =
        ((DEFAULT_OVERLAP_MS as f32 / 1000.0) * device_sample_rate as f32) as usize;
    // Trim silence out of each chunk only on the local route. Cloud STT runs
    // its own VAD server-side and our pipeline provably degrades quiet audio
    // for it (AUDIO-004), so the decision is delegated to the same pure
    // function the batch dictation path uses.
    let vad_trim = matches!(
        crate::preprocess::preprocess_route(stt.preprocessing_enabled, &stt.mode),
        crate::preprocess::PreprocessRoute::Full
    );
    let mix_active = matches!(source, crate::audio::AudioSource::Mix);
    let local_model_filename = stt.local_model.clone();
    let language = stt.language.clone();
    crate::log(&format!(
        "[Meeting] worker source={:?} mix_active={} stt_mode={} local_backend={} model={} lang={}",
        source, mix_active, stt.mode, stt.local_backend, local_model_filename, language
    ));

    // Resolve a usable local-whisper model up-front. If the user has a
    // configured `local_model` that doesn't exist on disk, fall back to
    // any other .bin in the models dir — better than silently producing
    // empty transcripts. Cloud mode ignores this.
    let resolved_local_model: Option<std::path::PathBuf> = if stt.mode == "cloud" {
        None
    } else {
        let primary = crate::local_stt::model_path(&local_model_filename);
        if primary.is_file() {
            Some(primary)
        } else {
            let dir = primary.parent().map(|p| p.to_path_buf());
            let alt = dir.and_then(|d| {
                std::fs::read_dir(&d).ok().and_then(|rd| {
                    rd.filter_map(|e| e.ok().map(|e| e.path())).find(|p| {
                        p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("bin")
                    })
                })
            });
            if let Some(ref p) = alt {
                crate::log(&format!(
                    "[Meeting] configured local_model='{}' missing — falling back to '{}'",
                    local_model_filename,
                    p.file_name().and_then(|s| s.to_str()).unwrap_or("?")
                ));
            } else {
                crate::log(&format!(
                    "[Meeting] configured local_model='{}' missing and no fallback found in models/",
                    local_model_filename
                ));
            }
            alt
        }
    };

    // Tokio runtime for cloud STT calls (built only if needed).
    let cloud_rt: Option<tokio::runtime::Runtime> = if stt.mode == "cloud" {
        match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => Some(rt),
            Err(e) => {
                crate::log(&format!("[Meeting] tokio runtime build failed: {}", e));
                None
            }
        }
    } else {
        None
    };

    // `samples_written` and `last_processed` are INDICES INTO THE BUFFER,
    // not totals: `drain_consumed_samples` removes audio that is already on
    // disk and shifts both cursors down by the same amount. Before that
    // (until 2026-09-04) the buffer only ever grew, holding every sample of
    // the meeting in RAM even though it was safely written — 0.366 MiB/s,
    // measured 459 MiB over 22 minutes, 2.6 GiB over two hours.
    let mut samples_written: usize = 0;
    let mut last_processed: usize = 0;
    // Monotonic count of everything written since the meeting began. The
    // capture-integrity ratio at stop needs a TOTAL, which the rebased
    // cursor above can no longer provide.
    let mut total_written: usize = 0;
    // What each source delivered, see `Captured`.
    let mut captured = Captured::default();
    // Per buffer: silence we put in minus samples we took out, so
    // `len - added` is what the source has delivered since the start.
    let mut mic_added: i64 = 0;
    let mut system_added: i64 = 0;
    let mut last_fsync = Instant::now();
    // Per-speaker accumulators. dedup_last_3_words is stateful per
    // speaker so they get independent contexts. The merged ordered
    // transcript lives in transcripts.txt (one labeled line per chunk
    // emitted in time order).
    let started = Instant::now();
    // Speaker labels routed by AudioSource. Mic-only and Mix put the
    // user-mic stream as "mic"; System-only puts the loopback as
    // "system" since there's no mic in that mode.
    let mic_label = match source {
        crate::audio::AudioSource::System => "system",
        _ => "mic",
    };

    let transcripts_path = dir.join("transcripts.txt");
    let transcripts_file = match OpenOptions::new()
        .create(true)
        .append(true)
        .open(&transcripts_path)
    {
        Ok(f) => f,
        Err(e) => {
            return MeetingResult {
                id,
                dir,
                transcript: String::new(),
                duration_secs: 0.0,
                chunk_count: 0,
                error: Some(format!("open transcripts.txt: {}", e)),
                speakers_labeled: false,
            };
        }
    };

    // Transcription runs on its own thread from here on. The handoff is a
    // bounded queue of owned windows; this thread keeps every cursor and
    // never waits on the other side. See `worker_loop`'s doc comment for
    // why that separation is not negotiable.
    let chunk_count_shared = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let windows_lost = Arc::new(AtomicBool::new(false));
    let behind_at = Arc::new(AtomicU64::new(0));
    let queue_depth = if stt.mode == "local" && stt.local_backend == "nemotron" {
        NEMOTRON_QUEUE_DEPTH
    } else {
        STT_QUEUE_DEPTH
    };
    let (stt_tx, stt_rx) = std::sync::mpsc::sync_channel::<SttJob>(queue_depth);
    let stt_ctx = SttThreadCtx {
        stt: stt.clone(),
        resolved_local_model,
        cloud_rt,
        language: language.clone(),
        vad_trim,
        mix_active,
        mic_label,
        device_sample_rate,
        system_sample_rate,
        dir_str: dir.to_string_lossy().to_string(),
        transcripts_file,
        chunk_count: Arc::clone(&chunk_count_shared),
        windows_lost: Arc::clone(&windows_lost),
        behind_at: Arc::clone(&behind_at),
    };
    let stt_handle = thread::Builder::new()
        .name("dimmy-meeting-stt".into())
        .spawn(move || stt_thread_loop(stt_rx, stt_ctx))
        .ok();
    if stt_handle.is_none() {
        // Could not spawn: record anyway. A meeting with audio and no
        // transcript is recoverable; the reverse is not.
        crate::log("[Meeting] could not spawn the transcription thread — recording audio only");
    }
    let mut stt_dropped_chunks: u32 = 0;
    let mut stt_disconnected_logged = false;
    // Recorded seconds not yet handed to the transcription thread for the
    // usage stats (see `SttJob::Chunk::stats_secs`).
    let mut pending_stats_secs: f64 = 0.0;
    let mut lost_claim = false;

    // Track sinks — created HERE (on the worker thread) because the
    // Vorbis encoder is !Send and can't cross the spawn boundary. Each
    // tries Ogg/Vorbis, falls back to WAV. audio(.ogg)=mix @ primary
    // rate, audio_mic=cleaned mic @ primary rate, audio_system=raw
    // loopback @ system rate (Mix mode only).
    let make_sink = |base: &str, rate: u32| -> Result<TrackSink, MeetingResult> {
        TrackSink::create(&dir, base, rate).map_err(|e| MeetingResult {
            id: id.clone(),
            dir: dir.clone(),
            transcript: String::new(),
            duration_secs: 0.0,
            chunk_count: 0,
            error: Some(e),
            speakers_labeled: false,
        })
    };
    let mut writer = match make_sink("audio", device_sample_rate) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let mut writer_mic = match make_sink("audio_mic", device_sample_rate) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let mut writer_system = if mix_active {
        match make_sink("audio_system", system_sample_rate) {
            Ok(s) => Some(s),
            Err(r) => return r,
        }
    } else {
        None
    };

    // Helper: read a slice of the SYNTHESIZED mix stream at the
    // primary's sample rate. Indices `start..end` are in mic-rate
    // samples. When the system loopback runs at a different rate
    // (typical: BT-HFP mic 16k + speakers A2DP 48k), the secondary
    // buffer fills `system_sample_rate / device_sample_rate` times
    // faster — we map each mic-rate sample to its time-aligned
    // secondary index via the rate ratio so the mix is
    // time-coherent. Without this, the mix WAV plays system content
    // at the wrong speed (3x slow mumbling at low pitch when
    // mic_sr=16k & system_sr=48k were mixed into a 16k container).
    // Both buffers are at the same canonical rate (48 kHz, enforced
    // by the resampler in audio.rs callbacks), so this is always 1.0.
    // Kept for backward compatibility — read-only diagnostic at info
    // level on entry.
    let _rate_ratio = system_sample_rate as f64 / device_sample_rate as f64;

    // ── Continuous secondary alignment ─────────────────────────
    //
    // The WASAPI loopback driver does NOT emit callbacks while the
    // default output device is silent (no apps producing audio).
    // The user-reported scenario "I talk to the mic for 10 s, THEN
    // I start the Teams call" makes the loopback wake up only at
    // t=10s. Without intervention, secondary[0] would land at
    // primary index 0, mixing the LATE loopback sample with the
    // EARLY mic sample → 10 s wall-clock skew.
    //
    // Robust fix: enforce the invariant `secondary.len() ==
    // primary.len()` at the top of every worker tick. We pad the
    // secondary buffer with zeros up to the primary's length under
    // a lock. When the loopback finally fires its first callback,
    // its samples are appended at the END of the padded zeros — at
    // a buffer index that corresponds to "wall-clock NOW" both for
    // primary and secondary. From that point on, every new chunk
    // appended by the cpal callback maps 1:1 to the simultaneously
    // arriving mic samples.
    //
    // Effect across the whole meeting:
    //   - audio_mic.wav    : full meeting duration
    //   - audio_system.wav : full meeting duration (zeros while the
    //                        loopback was dormant; real audio after)
    //   - audio.wav (mix)  : primary[i] + secondary[i], always
    //                        time-aligned regardless of when (or
    //                        how many times) the loopback woke up
    //
    // No timeout, no polling magic, no offset bookkeeping — just a
    // single resize() per tick under lock.
    //
    // Returns the length found and the zeros added.
    let align_secondary = |audio_buffer: &Arc<Mutex<Vec<f32>>>,
                           audio_buffer_secondary: &Arc<Mutex<Vec<f32>>>|
     -> (usize, usize) {
        if !mix_active {
            return (0, 0);
        }
        let p_len = audio_buffer.lock().map(|b| b.len()).unwrap_or(0);
        match audio_buffer_secondary.lock() {
            Ok(mut s) => {
                let found = s.len();
                if found < p_len {
                    s.resize(p_len, 0.0);
                }
                (found, s.len() - found)
            }
            Err(_) => (0, 0),
        }
    };

    // Mic-presence latch. The meeting clock is normally driven by the
    // PRIMARY (mic) buffer length — every WAV + STT cursor advances against
    // it. But a machine with NO microphone (no input device: the cpal
    // worker opens no stream, so `audio_buffer` never grows) would then
    // record NOTHING, silently discarding the system audio the tap IS
    // capturing into `audio_buffer_secondary`. So if the mic has produced
    // nothing after ~2 s of system-only audio, latch the clock onto the
    // secondary track (mic track becomes pure silence) until the mic
    // delivers its first sample. It can: an open that failed is retried
    // every few seconds (`audio.rs::OpenRetry`). One way only, so the clock
    // never flip-flops: a mic that dies later is `mic_lag_padding`'s case.
    // On Windows the loopback IS the primary device when there's no mic, so
    // `audio_buffer` always grows and this never triggers — no regression.
    let mic_grace_samples = (device_sample_rate as usize) * 2;
    let mut clock_decided = false;
    let mut clock_on_secondary = false;
    // See `mic_lag_padding`. Counted so the log says how much of the mic
    // track is silence we put there, not silence the mic delivered.
    let mic_lag_tolerance = device_sample_rate as usize * MIC_LAG_TOLERANCE_SECS;
    let mut mic_padded_samples: usize = 0;
    let mut mic_pad_count: u32 = 0;
    // Effective synth-stream length up to which we can drain this tick:
    // the secondary (system) buffer once the no-mic latch flipped, the
    // primary (mic) buffer otherwise.
    let effective_len = |clock_on_secondary: bool,
                         audio_buffer: &Arc<Mutex<Vec<f32>>>,
                         audio_buffer_secondary: &Arc<Mutex<Vec<f32>>>|
     -> Option<usize> {
        if clock_on_secondary {
            audio_buffer_secondary.lock().ok().map(|b| b.len())
        } else {
            audio_buffer.lock().ok().map(|b| b.len())
        }
    };

    // Track pause transitions so we can both (a) skip the paused
    // window when writing/transcribing and (b) emit a [paused N s]
    // marker to transcripts.txt on resume.
    let mut was_paused = false;
    // A `[paused]` line the queue had no room for. It used to be dropped,
    // and the recap then read the gap as continuous talk. Retried with
    // `try_send` every pass, ahead of the next window, so it keeps its place
    // in the timeline and this loop still never waits (THE AUDIO RULE).
    let mut pending_pause: Option<SttJob> = None;
    let mut pause_started_at: Option<Instant> = None;
    // Sum of paused-window durations, so the stop-time capture-ratio
    // guard compares audio-on-disk against REAL ACTIVE recording time
    // (elapsed minus pauses) instead of raw wall-clock.
    let mut total_paused_ms: u128 = 0;

    // Periodic diagnostic tick. Every 5 s log the state machine's view
    // of the worker:
    //   - elapsed (worker wall-clock)
    //   - primary_len / secondary_len (raw buffer sizes the worker sees)
    //   - clock_decided / clock_on_secondary (mic-presence latch)
    //   - samples_written / last_processed (how far the WAV writer and
    //     STT chunker have advanced)
    // Crucial when the user reports "meeting recorded nothing": a
    // primary_len stuck at 0 means the cpal mic callback never fired
    // (permission / device / sample-format) or the AEC worker never
    // drained a mic frame; a secondary_len stuck at 0 means the macOS
    // tap / SCKit fallback never pushed (audio-capture grant missing).
    let mut diag_last_log = Instant::now();

    loop {
        let cancelled = cancel.load(Ordering::SeqCst);
        thread::sleep(POLL_INTERVAL);
        if !owns_capture_buffers(claim) {
            lost_claim = true;
            break;
        }

        // Enforce the secondary-tracks-primary invariant. Zero-pads
        // the loopback buffer up to the mic buffer's length, so
        // every WAV cursor we maintain sees a time-coherent pair.
        let (system_len, zeros) = align_secondary(&audio_buffer, &audio_buffer_secondary);
        if captured.system_open_ms.is_none() && system_len as i64 > system_added {
            let paused_ms =
                total_paused_ms + pause_started_at.map_or(0, |t| t.elapsed().as_millis());
            captured.system_open_ms =
                Some(started.elapsed().as_millis().saturating_sub(paused_ms) as u64);
        }
        system_added += zeros as i64;

        // Periodic 5 s diagnostic. Cheap (two locks, one log line), and
        // worth its weight when the user files "meeting recorded nothing"
        // — primary_len stuck at 0 finger-prints a dead mic stream;
        // secondary_len stuck at 0 finger-prints a denied tap; both
        // growing but samples_written stuck finger-prints a pause-state
        // bug.
        if diag_last_log.elapsed() >= Duration::from_secs(5) {
            let p_len = audio_buffer.lock().map(|b| b.len()).unwrap_or(0);
            let s_len = audio_buffer_secondary.lock().map(|b| b.len()).unwrap_or(0);
            let elapsed = started.elapsed().as_secs_f64();
            crate::log(&format!(
                "[Meeting/diag] elapsed={:.1}s primary_len={} secondary_len={} clock_decided={} clock_on_secondary={} total_written={} write_cursor={} last_processed={} chunk_count={} paused={} mix_active={}",
                elapsed,
                p_len,
                s_len,
                clock_decided,
                clock_on_secondary,
                // Monotonic total: "stuck" here means the writer stalled.
                total_written,
                // Index into the DRAINED buffer. `primary_len - write_cursor`
                // is how far the writer trails the capture, which is the
                // number THE AUDIO RULE is about — it was invisible for one
                // build after the drain landed, because this line reported
                // only the total.
                samples_written,
                last_processed,
                chunk_count_shared.load(std::sync::atomic::Ordering::Relaxed),
                paused.load(Ordering::SeqCst),
                mix_active,
            ));
            diag_last_log = Instant::now();
        }

        // Decide the clock source once (see mic-presence latch above).
        if mix_active && !clock_decided {
            let p_len = audio_buffer.lock().map(|b| b.len()).unwrap_or(0);
            if p_len > 0 {
                clock_decided = true; // mic present → primary clock (default path)
            } else {
                let s_len = audio_buffer_secondary.lock().map(|b| b.len()).unwrap_or(0);
                if no_mic_detected(p_len, s_len, mic_grace_samples) {
                    clock_on_secondary = true;
                    clock_decided = true;
                    crate::log(
                        "[Meeting] no microphone detected — clocking off system audio (mic track will be silent)",
                    );
                }
            }
        }
        // The mic opened after all. Its first sample is happening now, so
        // silence goes in front of it up to what is already on disk; at
        // index 0 the writer, which is past that point, would never read it.
        if clock_on_secondary {
            if let Ok(mut b) = audio_buffer.lock() {
                if !b.is_empty() {
                    b.splice(0..0, std::iter::repeat_n(0.0, samples_written));
                    mic_added += samples_written as i64;
                    clock_on_secondary = false;
                }
            }
            if !clock_on_secondary {
                crate::log(&format!(
                    "[Meeting] the microphone started {:.1}s into the recording — clocking on it from here",
                    started.elapsed().as_secs_f64()
                ));
            }
        }

        // Pause gate. While paused: cpal is still filling the audio
        // buffers (we don't bounce the streams — that would race with
        // device acquisition on resume) but the worker simply doesn't
        // drain or transcribe. On resume, advance samples_written +
        // last_processed to the current buffer length so the paused
        // window doesn't end up in the WAV files or in the chunked
        // transcript timeline. A `[paused Ns]` marker is written
        // into transcripts.txt at the seam so the recap LLM sees the
        // discontinuity.
        let is_paused_now = paused.load(Ordering::SeqCst);
        if is_paused_now && !cancelled {
            if !was_paused {
                was_paused = true;
                pause_started_at = Some(Instant::now());
            }
            continue;
        }
        if was_paused && (!is_paused_now || cancelled) {
            // Resume edge OR stop-while-paused. In both cases drop the
            // paused window: advance the cursors past whatever cpal has
            // accumulated, so the audio captured during the user's
            // bathroom break / call interruption never lands in the
            // WAV files or the chunked transcript.
            was_paused = false;
            let dur_ms = pause_started_at
                .map(|t| t.elapsed().as_millis())
                .unwrap_or(0);
            pause_started_at = None;
            total_paused_ms += dur_ms;
            let snap = effective_len(clock_on_secondary, &audio_buffer, &audio_buffer_secondary)
                .unwrap_or_default();
            crate::log(&format!(
                "[Meeting] {}{} ms — skipping {} mic-rate samples",
                if cancelled {
                    "stop while paused after "
                } else {
                    "resumed after "
                },
                dur_ms,
                snap.saturating_sub(samples_written)
            ));
            samples_written = snap;
            last_processed = snap;
            // Note the gap in the transcripts file so the recap LLM sees
            // the timeline jump. Queued rather than written here so it
            // keeps its position relative to the surrounding chunks — and
            // so this thread never touches the transcripts file.
            pending_pause = Some(SttJob::Paused {
                elapsed_ms: started.elapsed().as_millis(),
                dur_ms,
            });
        }
        if let Some(job) = pending_pause.take() {
            if let Err(std::sync::mpsc::TrySendError::Full(job)) = stt_tx.try_send(job) {
                pending_pause = Some(job);
            }
        }

        // A mic that is muted, dead or rebuilding must not hold the system
        // track back (see `mic_lag_padding`). Only on the mic clock: on the
        // system clock `slice_or_zeros` already fills the mic. At stop the
        // tolerance drops to zero so no captured system audio stays in RAM.
        // Two short locks, never nested, the same as `align_secondary`.
        if mix_active && clock_decided && !clock_on_secondary {
            let tolerance = if cancelled { 0 } else { mic_lag_tolerance };
            let s_len = audio_buffer_secondary.lock().map(|b| b.len()).unwrap_or(0);
            let pad = match audio_buffer.lock() {
                Ok(mut b) => {
                    let pad = mic_lag_padding(b.len(), s_len, tolerance);
                    if pad > 0 {
                        let new_len = b.len() + pad;
                        b.resize(new_len, 0.0);
                    }
                    pad
                }
                Err(_) => 0,
            };
            if pad > 0 {
                mic_added += pad as i64;
                mic_padded_samples += pad;
                mic_pad_count += 1;
                if mic_pad_count == 1 || mic_pad_count.is_multiple_of(100) {
                    crate::log(&format!(
                        "[Meeting] mic is behind the system audio (muted, dead or reopening) — \
                         filled {:.1}s with silence so the recording keeps up \
                         ({:.1}s in {} fill(s) so far)",
                        pad as f64 / device_sample_rate as f64,
                        mic_padded_samples as f64 / device_sample_rate as f64,
                        mic_pad_count
                    ));
                }
            }
        }

        // Take a snapshot of the SYNCED stream length up to which we'll
        // process this iteration (mic clock by default, system clock once
        // the no-mic latch flipped).
        let buf_len_now =
            match effective_len(clock_on_secondary, &audio_buffer, &audio_buffer_secondary) {
                Some(n) => n,
                None => continue,
            };

        if !owns_capture_buffers(claim) {
            lost_claim = true;
            break;
        }
        // Stream new samples into the WAV files at NATIVE sample rate
        // (no downsample). Three writers fan out:
        //   audio.wav         = mix (synth = primary + secondary clamped)
        //   audio_mic.wav     = primary buffer (cleaned mic post-AEC)
        //   audio_system.wav  = secondary buffer (raw loopback) — Mix only
        if buf_len_now > samples_written {
            // Per-track windows for this tick. `slice_or_zeros` copies ONLY
            // the [samples_written, buf_len_now] window (not the whole
            // buffer) and zero-fills any short tail, so all three vecs are
            // EXACTLY that window long and the WAV writers stay in lockstep.
            // With a mic present this is byte-identical to the old read
            // (primary[w], secondary[w], their clamped sum); with no mic the
            // mic window is silence and the mix IS the system audio. Each
            // buffer is locked once, briefly.
            let win = buf_len_now - samples_written;
            let new_mic: Vec<f32> = match audio_buffer.lock() {
                Ok(b) => {
                    captured.mic = b.len() as i64 - mic_added;
                    slice_or_zeros(&b, samples_written, buf_len_now)
                }
                Err(_) => vec![0.0; win],
            };
            if captured.mic_open_ms.is_none() && captured.mic > 0 {
                captured.mic_open_ms = Some(
                    started
                        .elapsed()
                        .as_millis()
                        .saturating_sub(total_paused_ms) as u64,
                );
            }
            let new_system: Vec<f32> = if mix_active {
                match audio_buffer_secondary.lock() {
                    Ok(b) => {
                        captured.system = b.len() as i64 - system_added;
                        slice_or_zeros(&b, samples_written, buf_len_now)
                    }
                    Err(_) => vec![0.0; win],
                }
            } else {
                Vec::new()
            };
            let new_synth: Vec<f32> = if mix_active {
                mix_windows(&new_mic, &new_system)
            } else {
                new_mic.clone()
            };

            // Fan out to the three track sinks (Ogg/Vorbis or WAV fallback;
            // each handles its own f32→encoded conversion + error logging).
            writer.write(&new_synth);
            writer_mic.write(&new_mic);
            if let Some(ref mut w) = writer_system {
                w.write(&new_system);
            }
            total_written += buf_len_now - samples_written;
            samples_written = buf_len_now;

            if last_fsync.elapsed() >= FSYNC_INTERVAL {
                writer.flush();
                writer_mic.flush();
                if let Some(ref mut w) = writer_system {
                    w.flush();
                }
                last_fsync = Instant::now();
            }
        }

        // Hand a window to the transcription thread if enough new audio
        // has accumulated. EXTRACTION ONLY: the slices are copied out
        // from under the buffer lock and given away. This loop never runs
        // a model, never calls the host, and never blocks on either.
        let want_end = last_processed + chunk_samples;
        if buf_len_now >= want_end || (cancelled && buf_len_now > last_processed) {
            let start = last_processed.saturating_sub(overlap_samples);
            let end = if cancelled {
                // Final window. Normally this is one chunk's worth or less,
                // but if the transcriber fell far behind, `buf_len_now` can
                // be minutes away — one giant slice would allocate hundreds
                // of MB and hand whisper an input it cannot use anyway. Cap
                // it; the audio is on disk regardless and "Regenerate
                // transcript" can redo the lot from the file.
                let capped = (last_processed + chunk_samples * 4).min(buf_len_now);
                if capped < buf_len_now {
                    windows_lost.store(true, Ordering::SeqCst);
                    crate::log(&format!(
                        "[Meeting] final window capped: {} of {} samples transcribed at stop \
                         (transcriber was behind) — audio is complete on disk, \
                         use Regenerate transcript",
                        capped - last_processed,
                        buf_len_now - last_processed
                    ));
                }
                capped
            } else {
                want_end.min(buf_len_now)
            };

            // Per-track chunk reads. mic_chunk = primary buffer slice
            // (cleaned mic in Mix mode, raw input in Mic-only or the
            // loopback in System-only). system_chunk = secondary buffer
            // slice — only populated in Mix mode.
            let mic_chunk: Vec<f32> = match audio_buffer.lock() {
                Ok(b) if end <= b.len() => b[start..end].to_vec(),
                _ => Vec::new(),
            };
            // System chunk: aligned 1:1 with mic chunk thanks to the
            // align_secondary invariant; same window indices.
            let system_chunk: Vec<f32> = if mix_active {
                match audio_buffer_secondary.lock() {
                    Ok(b) if end <= b.len() => b[start..end].to_vec(),
                    _ => Vec::new(),
                }
            } else {
                Vec::new()
            };

            // try_send, never send: a full queue means the machine cannot
            // transcribe as fast as it records, and the correct answer is
            // to drop TRANSCRIPT and keep recording. Blocking here would
            // reintroduce exactly the coupling this split removes.
            // Time captured for this window counts regardless of whether the
            // transcriber takes it: the audio IS recorded. Deliberately the
            // same `end - start` span (overlap included) the stats have
            // always used, so the Settings "Time saved" figure does not
            // shift. A dropped window's seconds ride on the next job.
            pending_stats_secs += (end - start) as f64 / device_sample_rate as f64;
            let job = SttJob::Chunk {
                mic: mic_chunk,
                system: system_chunk,
                elapsed_ms: started.elapsed().as_millis(),
                // Everything up to `samples_written` is on disk, and the
                // buffer index maps to the file one-to-one behind it.
                track_start: total_written.saturating_sub(samples_written - start),
                stats_secs: pending_stats_secs,
            };
            match stt_tx.try_send(job) {
                Ok(()) => pending_stats_secs = 0.0,
                Err(std::sync::mpsc::TrySendError::Full(_)) => {
                    windows_lost.store(true, Ordering::SeqCst);
                    stt_dropped_chunks += 1;
                    if stt_dropped_chunks == 1 || stt_dropped_chunks.is_multiple_of(10) {
                        crate::log(&format!(
                            "[Meeting] transcription is behind — dropped {} window(s) so far; \
                             audio recording is UNAFFECTED \
                             (regenerate the transcript afterwards)",
                            stt_dropped_chunks
                        ));
                    }
                    // Tell the user ONCE, while it is still happening and
                    // they can act on it. Finding out at stop time is too
                    // late to change engine for this meeting. The
                    // transcription thread sends it: a host callback or a
                    // telemetry call could block this loop.
                    if stt_dropped_chunks == 1 {
                        behind_at.store(started.elapsed().as_secs() + 1, Ordering::SeqCst);
                    }
                }
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                    // Transcriber died. Keep recording; say so once.
                    if !stt_disconnected_logged {
                        stt_disconnected_logged = true;
                        crate::log(
                            "[Meeting] transcription thread is gone — continuing to record audio",
                        );
                    }
                }
            }

            last_processed = end;
        }

        // Reclaim what is finished with. The audio is already in the Ogg
        // files; keeping it in RAM as well cost 0.366 MiB/s for the whole
        // meeting — 459 MiB at 22 minutes, 2.6 GiB over two hours, measured
        // 2026-09-04. Both buffers are drained by the SAME amount so the
        // mic/system alignment `align_secondary` maintains is preserved, and
        // both cursors shift down with them.
        //
        // Skipped while paused: the pause/resume edge re-derives both
        // cursors from the live buffer length, and moving the floor out from
        // under it would make the resume skip the wrong window.
        if !owns_capture_buffers(claim) {
            lost_claim = true;
            break;
        }
        if !is_paused_now {
            let drop_n = drainable_samples(
                samples_written,
                last_processed,
                overlap_samples,
                DRAIN_THRESHOLD_SAMPLES,
            );
            if drop_n > 0 {
                // The buffer the cursors index. With no mic that is the
                // system one, and the mic's is left alone: it is empty, or
                // holds the first samples of a mic that just opened.
                let clock = if clock_on_secondary {
                    &audio_buffer_secondary
                } else {
                    &audio_buffer
                };
                let mut dropped = 0usize;
                if let Ok(mut b) = clock.lock() {
                    let n = drop_n.min(b.len());
                    b.drain(..n);
                    dropped = n;
                }
                if dropped > 0 {
                    if mix_active && !clock_on_secondary {
                        if let Ok(mut s) = audio_buffer_secondary.lock() {
                            let n = dropped.min(s.len());
                            s.drain(..n);
                            system_added -= n as i64;
                        }
                    }
                    if clock_on_secondary {
                        system_added -= dropped as i64;
                    } else {
                        mic_added -= dropped as i64;
                    }
                    samples_written -= dropped;
                    last_processed -= dropped;
                }
            }
        }

        if cancelled {
            break;
        }
    }

    // ORDER MATTERS. Close the audio FIRST, then wait on the transcriber.
    //
    // The Ogg trailer / WAV header rewrite is what makes the recording a
    // valid, seekable file. Doing it before the join means a wedged
    // transcriber can cost the tail of the transcript and nothing else —
    // the audio is already complete and playable on disk by the time we
    // wait for anything.
    //
    // Collect the FIRST failure into MeetingResult.error — a finalize
    // error (disk-full mid-header-rewrite) leaves the audio file
    // incomplete on disk and the user must hear about it at stop time.
    let mut finalize_error: Option<String> = None;
    if let Err(e) = writer.finalize() {
        finalize_error.get_or_insert(format!("audio track incomplete: {e}"));
    }
    if let Err(e) = writer_mic.finalize() {
        finalize_error.get_or_insert(format!("mic track incomplete: {e}"));
    }
    if let Some(w) = writer_system {
        if let Err(e) = w.finalize() {
            finalize_error.get_or_insert(format!("system track incomplete: {e}"));
        }
    }

    // Sentry only from here on: the sinks are final, so a report that waits
    // on a lock can no longer cost a sample (THE AUDIO RULE).
    if finalize_error.is_some() {
        crate::telemetry::report(
            crate::telemetry::Subsystem::Meeting,
            "finalize_failed",
            "",
            finalize_error.as_deref().unwrap_or(""),
        );
    }
    if stt_handle.is_none() {
        crate::telemetry::report(
            crate::telemetry::Subsystem::Meeting,
            "stt_thread_spawn_failed",
            "",
            "",
        );
    }
    if lost_claim {
        crate::telemetry::report(
            crate::telemetry::Subsystem::Meeting,
            "capture_buffers_taken",
            "",
            "",
        );
        crate::log(
            "[Meeting] a newer meeting took over the capture buffers before this one \
             finished — stopped touching them; this meeting's audio up to here is on disk",
        );
    }
    // Done with the shared buffers: hand them back, and their memory with
    // them, before the long wait on the transcriber. A dictation may start
    // from here on without anything clearing its audio later (2026-11-09).
    crate::capture::meeting_released(claim, &[&audio_buffer, &audio_buffer_secondary]);
    // The sinks are final, so a slow write here can no longer cost a sample.
    if pending_stats_secs > 0.0 {
        let _ = crate::ffi::dimmy_update_stats(0, pending_stats_secs);
    }
    // Read here, not after the transcriber's join: a 37 s drain made a complete
    // 157 s recording read as 197 s and raised the capture-ratio alarm below.
    let duration_secs = started.elapsed().as_secs_f64();

    // Audio is safe. NOW wait for the transcriber to drain what is queued.
    //
    // Dropping the sender ends its `recv()` once the queue empties. The
    // wait is bounded twice over: the queue holds at most STT_QUEUE_DEPTH
    // windows, and the join gives up after 90 s. A transcriber wedged
    // inside a model call is abandoned (it holds no lock the audio path
    // needs, and the process is about to be idle) — we keep the chunk
    // count it reached and move on.
    // The sinks are final: one last try for a pause line still waiting.
    if let Some(job) = pending_pause.take() {
        let _ = stt_tx.try_send(job);
    }
    drop(stt_tx);
    // Say what the wait IS. Stopping a meeting whose transcriber is behind
    // leaves the user on "Wrapping up..." for up to 90 s with nothing
    // happening and no way to tell working from wedged — measured at 90 s
    // exactly on 2026-09-04, with 42 windows outstanding. The recap has not
    // even been dispatched yet at this point, so there is no stream to show
    // and only the core knows why.
    //
    // Emitted HERE and not from the capture loop: the audio sinks are
    // already finalized above, so a host callback that blocks can no longer
    // cost a single sample.
    if stt_handle.is_some() {
        crate::ffi::emit_event(
            "meeting_finishing_transcription",
            &serde_json::json!({ "dropped_windows": stt_dropped_chunks }).to_string(),
        );
    }
    // `unknown`, never `silent`, when the transcriber cannot report.
    let unknown = || serde_json::json!({ "status": "unknown" });
    let (stt_fallback, speakers_labeled, transcript_meta) = match stt_handle {
        Some(h) => match join_bounded(h, Duration::from_secs(90)) {
            BoundedJoin::Done(o) => (o.fallback, o.speakers_labeled, o.transcript),
            BoundedJoin::Panicked => {
                crate::log("[Meeting] transcription thread panicked — audio is unaffected");
                (String::new(), false, unknown())
            }
            BoundedJoin::TimedOut => {
                crate::telemetry::report(
                    crate::telemetry::Subsystem::Meeting,
                    "stt_join_timeout",
                    "",
                    "",
                );
                crate::log(
                    "[Meeting] transcription thread still busy at stop — abandoning it; \
                     the recording and everything transcribed so far are already on disk",
                );
                (String::new(), false, unknown())
            }
        },
        None => (String::new(), false, unknown()),
    };
    if stt_dropped_chunks > 0 {
        crate::log(&format!(
            "[Meeting] {} window(s) never reached the transcriber (machine slower than realtime); \
             audio.ogg is complete — Regenerate transcript re-runs the whole recording",
            stt_dropped_chunks
        ));
    }
    if mic_padded_samples > 0 {
        crate::log(&format!(
            "[Meeting] the mic fell behind {} time(s): {:.1}s of the mic track is silence \
             Dimmy added so the system audio was written in full",
            mic_pad_count,
            mic_padded_samples as f64 / device_sample_rate as f64
        ));
    }
    let chunk_count = chunk_count_shared.load(std::sync::atomic::Ordering::Relaxed);

    captured.written = total_written;
    #[cfg(test)]
    {
        *LAST_CAPTURED.lock().unwrap() = Some(captured);
    }

    // Capture-integrity guard — the meeting sibling of the dictation
    // capture-ratio at StopRec (ffi.rs). Compares audio actually on disk
    // (`samples_written` at the canonical rate) against the REAL ACTIVE
    // recording time (elapsed minus paused windows). A healthy meeting is
    // ~1.0. Each track is padded up to the other, so a low ratio means BOTH
    // sources fell short: devices that did not deliver, or capture at the
    // wrong rate — the "voce accelerata 3×" class (a BT headset flipping
    // A2DP↔HFP mid-meeting → ratio ~0.33). The per-source numbers say
    // which. WARN-not-assert: it is device-dependent, not a logic bug, and
    // crashing at stop would lose the whole recording.
    {
        let active_secs = (duration_secs - total_paused_ms as f64 / 1000.0).max(0.0);
        if let Some(r) = capture_ratio(&captured, device_sample_rate, active_secs) {
            if r.ratio < 0.85 {
                crate::log(&format!(
                    "[Meeting] WARN capture ratio {:.0}% of {:.1}s — mic delivered {}% (open: {}), \
                     system {}%; devices that did not deliver, or an input rate drift",
                    r.ratio * 100.0,
                    r.counted_secs,
                    r.mic_pct,
                    r.mic_open,
                    r.system_pct
                ));
            }
            crate::telemetry::track(crate::telemetry::Event::MeetingCaptureRatio {
                ratio_bucket: crate::telemetry::sanitize::bucket_capture_ratio(r.ratio),
                mic_pct: r.mic_pct,
                system_pct: r.system_pct,
                mic_open_bucket: r.mic_open,
            });
        }
    }
    finalize_meeting_meta(&dir, &id, duration_secs, chunk_count, transcript_meta);

    // Build the final transcript: time-ordered labeled stream read
    // back from transcripts.txt (one line per chunk, format
    // `[hh:mm:ss] [speaker] text`). The timestamp prefix is preserved
    // so the LLM recap can use timestamps for diarization context.
    // Falls back to a per-speaker concat if the file read fails.
    let merged_transcript = std::fs::read_to_string(&transcripts_path)
        .ok()
        .filter(|s| !s.trim().is_empty())
        // Fallback: the transcriber's own accumulators, returned when it
        // joined cleanly. Empty when it was abandoned — the audio file is
        // complete either way.
        .unwrap_or(stt_fallback);

    MeetingResult {
        id,
        dir,
        transcript: merged_transcript,
        duration_secs,
        chunk_count,
        error: finalize_error,
        speakers_labeled,
    }
}

/// Tiny RFC4122-v4 UUID generator. Avoids pulling in a uuid crate
/// for one usage. Variant + version bits set per spec; randomness
/// from the OS via the rand crate (already a transitive dep).
fn uuid_v4_simple() -> String {
    let mut bytes = [0u8; 16];
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::SeqCst);
    let now_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    // Mix counter + nanos into the 16 bytes — not cryptographically
    // strong but sufficient for unique per-meeting directory names.
    let mut seed = now_ns ^ (counter.wrapping_mul(0x9E3779B97F4A7C15));
    for b in bytes.iter_mut() {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        *b = (seed >> 56) as u8;
    }
    bytes[6] = (bytes[6] & 0x0F) | 0x40; // version 4
    bytes[8] = (bytes[8] & 0x3F) | 0x80; // RFC4122 variant
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3],
        bytes[4], bytes[5],
        bytes[6], bytes[7],
        bytes[8], bytes[9],
        bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
    )
}

/// Persist the post-process LLM output (recap + actions) into the
/// meeting directory. The C#/Swift host calls this after running
/// `dimmy_process_with_llm` against the full transcript. Splitting
/// LLM execution from persistence keeps Rust free of HTTP-runtime
/// concerns specific to the meeting flow — the existing LLM client
/// is already wired through dimmy_process_with_llm.
///
/// Also extracts the meeting title from the first Markdown H1 of the
/// recap and writes it into `meta.json`. All recap templates across
/// providers (cloud, local, CLI subscription, Claude Desktop MCP)
/// follow the same convention — first line is `# Short title`. The
/// extracted title is what the UI shows in the meeting list; if no
/// title is parseable the UI falls back to the meeting id.
pub fn save_post_process(
    meeting_dir: &std::path::Path,
    recap_md: &str,
    actions_json: &str,
    translated: Option<&str>,
    model: Option<&str>,
) -> Result<(), String> {
    if !recap_md.trim().is_empty() {
        let marked = mark_ai_generated(recap_md, model);
        std::fs::write(meeting_dir.join("recap.md"), &marked)
            .map_err(|e| format!("write recap.md: {}", e))?;
        // Title sync: best-effort, never fail the save. Parse the ORIGINAL:
        // the marker is placed so it cannot disturb this, but not depending
        // on that is free.
        let title = parse_recap_title(recap_md);
        update_meta(meeting_dir, |obj| {
            if let Some(title) = &title {
                obj.insert("title".into(), serde_json::Value::String(title.clone()));
            }
            obj.insert("stage".into(), "recapped".into());
            obj.insert(
                "recap".into(),
                serde_json::json!({ "status": "saved", "at": unix_now_secs() }),
            );
        });
    }
    if !actions_json.trim().is_empty() {
        std::fs::write(meeting_dir.join("actions.json"), actions_json)
            .map_err(|e| format!("write actions.json: {}", e))?;
    }
    if let Some(t) = translated {
        if !t.trim().is_empty() {
            std::fs::write(meeting_dir.join("translated.txt"), t)
                .map_err(|e| format!("write translated.txt: {}", e))?;
        }
    }
    Ok(())
}

/// Machine-readable marker stamped on every recap Dimmy writes.
///
/// EU AI Act art. 50(2) requires the provider of a system that generates
/// synthetic text to mark its outputs "in a machine-readable format and
/// detectable as artificially generated". A recap is genuinely new text —
/// a summary with decisions and action items — so it is in scope.
///
/// Dictation, filler removal and translation are NOT: 50(2) exempts a system
/// that "performs an assistive function for standard editing or does not
/// substantially alter the input data or its semantics". Stamping every
/// dictated sentence would also be actively hostile, since that text goes
/// straight into whatever app the user is typing in.
///
/// Not a lawyer; the classification of the recap is the point to put in front
/// of one if certainty is needed.
pub const AI_GENERATED_TAG: &str = "<!-- dimmy-ai-generated: true; by: Dimmy -->";

/// Prepare a recap to leave Dimmy for somewhere a human will read it and
/// Dimmy's HTML comments will not survive (Notion today).
///
/// Two jobs. It strips Dimmy's internal `<!-- dimmy-* -->` tags, which would
/// otherwise either vanish silently or land as literal text in the page. And
/// it prepends the VISIBLE notice, because that is the surface where a recap
/// is most likely to be shared onward: the machine-readable marker alone would
/// be lost in the conversion, taking the art. 50 marking with it.
///
/// Pure, so it is testable and so the next integration that needs it does not
/// grow its own copy.
pub fn recap_for_sharing(recap_md: &str, lang: &str) -> String {
    let body: String = recap_md
        .lines()
        .filter(|l| {
            let t = l.trim();
            !(t.starts_with("<!--") && t.contains("dimmy-") && t.ends_with("-->"))
        })
        .collect::<Vec<_>>()
        .join("\n");

    let title = ai_notice_text("title", lang).unwrap_or_default();
    let hint = ai_notice_text("hint", lang).unwrap_or_default();
    let notice = format!("> **{}** {}", title.trim(), hint.trim());

    let trimmed = body.trim_start_matches('\n');
    if trimmed.trim().is_empty() {
        return notice;
    }
    format!("{notice}\n\n{trimmed}")
}

/// Localized notice shown ABOVE a recap in the UI.
///
/// Art. 50(2) is satisfied by `AI_GENERATED_TAG`, which is machine-readable
/// but invisible. Art. 50(5) additionally wants information that is "clear and
/// distinguishable, at the latest at the time of the first interaction" — that
/// one only counts if a human SEES it, so it is a separate, visible string.
///
/// Lives in the core for the same reason `consent::ui_text` does: hardcoding it
/// host-side once already left half a legal notice in English while the rest
/// was localized. `kind` is `"title"` or `"hint"`; unknown kinds return `None`
/// so the FFI can reject them. ASCII-apostrophe style matches `consent`.
pub fn ai_notice_text(kind: &str, lang: &str) -> Option<String> {
    let l = crate::consent::norm_lang(lang);
    let s = match kind {
        "title" => match l {
            "it" => "Riassunto generato con AI",
            "es" => "Resumen generado con IA",
            "fr" => "Resume genere par IA",
            "de" => "Mit KI erstellte Zusammenfassung",
            "pt" => "Resumo gerado por IA",
            _ => "AI-generated summary",
        },
        "hint" => match l {
            "it" => "Rileggilo prima di condividerlo.",
            "es" => "Revisalo antes de compartirlo.",
            "fr" => "Relisez-le avant de le partager.",
            "de" => "Vor dem Teilen bitte pruefen.",
            "pt" => "Revise antes de compartilhar.",
            _ => "Review it before sharing.",
        },
        _ => return None,
    };
    Some(s.to_string())
}

/// Build the machine-readable marker, optionally naming the model.
///
/// The model id is filtered to `[A-Za-z0-9 / . - _ : +]` — an id carrying a
/// `>` or a `--` would terminate or corrupt the HTML comment and could push
/// arbitrary text into the recap body. Real ids
/// (`accounts/fireworks/models/kimi-k3`, `claude-opus-5`) pass untouched; a
/// value that filters down to nothing falls back to the plain marker rather
/// than emitting an empty `model:` field.
fn build_ai_tag(model: Option<&str>) -> String {
    let cleaned = model
        // Hosts pass `recap_model_override` straight through, which carries
        // the picker's `cloud:` / `local:` prefix. Strip it here rather than
        // in each host so Windows and macOS cannot drift on what the marker
        // says (and so `local:gemma-3.gguf` reads as the model, not a mode).
        .map(|m| {
            m.strip_prefix("cloud:")
                .or_else(|| m.strip_prefix("local:"))
                .unwrap_or(m)
        })
        .map(|m| {
            m.chars()
                .filter(|c| {
                    c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '-' | '_' | ':' | '+')
                })
                .collect::<String>()
        })
        .filter(|m| !m.is_empty() && !m.contains("--"));
    match cleaned {
        Some(m) => format!("<!-- dimmy-ai-generated: true; by: Dimmy; model: {m} -->"),
        None => AI_GENERATED_TAG.to_string(),
    }
}

/// Stamp `AI_GENERATED_TAG` on a recap, idempotently.
///
/// Placement follows the convention already in the file: a leading `# Title`
/// stays the first non-empty line and the tag goes on line 2, exactly like
/// `<!-- dimmy-type: KEY -->`. That is load-bearing — `parse_recap_title`
/// aborts unless the first non-empty line is an H1, so anything placed above
/// it (YAML front-matter included) silently breaks title sync. Measured on the
/// real corpus: 30 of 54 recaps carry an H1 and would have lost their title.
///
/// Idempotent because regenerating a recap re-saves it, and stacking markers
/// would be both ugly and wrong.
///
/// `model` names the model that wrote the recap, for provenance — with 40+
/// selectable models "generated by AI" no longer says much. It is deliberately
/// confined to this machine-readable marker: the user-visible art. 50 notice is
/// a localized disclosure, and an id like
/// `accounts/fireworks/models/kimi-k3` would clutter it without adding
/// anything the regulation asks for. Pass `None` when the writer is genuinely
/// unknown — a wrong attribution is worse than an absent one.
pub fn mark_ai_generated(recap_md: &str, model: Option<&str>) -> String {
    if recap_md.contains("dimmy-ai-generated:") {
        return recap_md.to_string();
    }
    if recap_md.trim().is_empty() {
        return recap_md.to_string();
    }

    // Insert after a leading H1 when there is one, else at the very top.
    // Anything else (the LLM often opens with `## Context`) already returns
    // None from parse_recap_title, so a tag on line 1 costs nothing there.
    //
    // Splice by byte offset instead of rebuilding the document from
    // `lines()`: that iterator strips the `\r` of a CRLF pair, so re-emitting
    // each line with a bare `\n` silently dropped one byte per line. On a
    // CRLF recap that loss outweighs the inserted tag and tripped the
    // no-content-lost postcondition below — taking the process down, since
    // this runs under an `extern "C"` frame that cannot unwind. Splicing
    // keeps every original byte (line endings included) and only ever adds.
    // Burned 2026-08-11: Kimi K3 via Fireworks answers in CRLF, where every
    // previously-tested provider used LF.
    let mut line_start = 0usize;
    let mut first_content: Option<(usize, usize)> = None;
    for line in recap_md.split_inclusive('\n') {
        if !line.trim().is_empty() {
            first_content = Some((line_start, line_start + line.len()));
            break;
        }
        line_start += line.len();
    }
    let Some((start, end)) = first_content else {
        return recap_md.to_string();
    };

    let tag = build_ai_tag(model);
    let mut out = String::with_capacity(recap_md.len() + tag.len() + 2);
    if recap_md[start..end].trim_start().starts_with("# ") {
        // Title line: tag goes on the line after it.
        out.push_str(&recap_md[..end]);
        if !out.ends_with('\n') {
            out.push('\n'); // no trailing newline in the source
        }
        out.push_str(&tag);
        out.push('\n');
        out.push_str(&recap_md[end..]);
    } else {
        // Not a title: tag goes above the first content line.
        out.push_str(&recap_md[..start]);
        out.push_str(&tag);
        out.push('\n');
        out.push_str(&recap_md[start..]);
    }

    // Postconditions: the marker is present exactly once, and no content was
    // lost. The second is the one that matters — this runs on the user's only
    // copy of a meeting summary.
    assert_eq!(
        out.matches("dimmy-ai-generated:").count(),
        1,
        "mark_ai_generated must stamp exactly one marker"
    );
    assert!(
        out.len() >= recap_md.len(),
        "mark_ai_generated must not drop recap content"
    );
    out
}

/// Extract a meeting title from a recap Markdown blob. Rule: the
/// first non-empty line must be a Markdown H1 (`# Title`). Returns
/// None if the first non-empty line is not a heading, or the title
/// is empty / unreasonably long (>200 chars guards against the LLM
/// emitting the entire recap on a single H1 line).
///
/// This is the single source of truth used everywhere a recap lands
/// — the FFI `save_post_process` path and the standalone mcp-server
/// `save_recap` tool both call `parse_recap_title` to keep the title
/// in meta.json in sync regardless of which provider produced the
/// recap.
pub fn parse_recap_title(recap_md: &str) -> Option<String> {
    for line in recap_md.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("# ") {
            let title = rest.trim().trim_matches(|c: char| {
                // Strip trailing punctuation noise the LLM sometimes
                // leaks (`# Title.` or `# Title :`).
                c == '.' || c == ':' || c == ',' || c.is_whitespace()
            });
            if title.is_empty() || title.len() > 200 {
                return None;
            }
            return Some(title.to_string());
        }
        // First non-empty line wasn't a heading — abort. Don't scan
        // further lines; the convention is "title is first or
        // nothing".
        return None;
    }
    None
}

/// Update `<meeting_dir>/meta.json` with the given `title` field,
/// preserving every other field already in the file. Best-effort —
/// silent on errors because the title is metadata polish, not load-
/// bearing data.
/// Does this meeting already carry a name?
///
/// The caller that matters is the calendar link: it names a meeting after
/// the invite, but only while nothing better exists. A recap heading is
/// derived from what was actually said, so it outranks the invite subject
/// and must not be overwritten by confirming an event afterwards.
pub fn meeting_has_title(meeting_dir: &std::path::Path) -> bool {
    std::fs::read_to_string(meeting_dir.join("meta.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v["title"].as_str().map(|t| !t.trim().is_empty()))
        .unwrap_or(false)
}

pub fn update_meeting_meta_title(meeting_dir: &std::path::Path, title: &str) {
    update_meta(meeting_dir, |obj| {
        obj.insert("title".into(), serde_json::Value::String(title.to_string()));
    });
}

/// The `meta.json` layout this core writes. 2 = `schema`, `stage`,
/// `transcript` and `recap` are present; a folder without `schema` was
/// written by an older build and its stage is derived from its files.
pub const META_SCHEMA: u32 = 2;

fn unix_now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// The one way the core changes a meeting's `meta.json`: read, change,
/// write atomically (a crash mid-write used to leave a truncated file and
/// a meeting the lists could not date). Every field the change does not
/// touch survives: the list orders by `started_at`, and a wholesale
/// rewrite that dropped it made a renamed meeting jump to the top.
pub fn update_meta(
    meeting_dir: &std::path::Path,
    change: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>),
) {
    let path = meeting_dir.join("meta.json");
    let mut obj: serde_json::Map<String, serde_json::Value> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    change(&mut obj);
    obj.insert("schema".into(), serde_json::json!(META_SCHEMA));
    match serde_json::to_string_pretty(&obj) {
        Ok(serialized) => {
            if let Err(e) = crate::write_atomic(&path, serialized.as_bytes()) {
                crate::log(&format!("[Meeting] meta.json write failed: {e}"));
            }
        }
        Err(e) => crate::log(&format!("[Meeting] meta.json serialize failed: {e}")),
    }
}

/// Merge the end-of-meeting fields into the existing `meta.json` instead
/// of replacing the file. The start-time write (`started_at`, `id`,
/// `device_sample_rate`, …) MUST survive: the UI orders the meeting list
/// by `started_at` (falling back to file mtime), so a wholesale rewrite
/// here — which dropped `started_at` — meant a later title edit (which
/// also rewrites meta.json and bumps the dir mtime) made the meeting jump
/// to the top of the list. Preserving `started_at` keeps the date stable.
fn finalize_meeting_meta(
    meeting_dir: &std::path::Path,
    id: &str,
    duration_secs: f64,
    chunk_count: u32,
    transcript: serde_json::Value,
) {
    update_meta(meeting_dir, |obj| {
        obj.insert("id".into(), serde_json::Value::String(id.to_string()));
        obj.insert("duration_secs".into(), serde_json::json!(duration_secs));
        obj.insert("chunk_count".into(), serde_json::json!(chunk_count));
        obj.insert("transcript".into(), transcript);
        obj.insert("stage".into(), "stopped".into());
        obj.insert("ended_at".into(), serde_json::json!(unix_now_secs()));
    });
}

/// The containers a meeting track may be stored in, in the order a lookup
/// tries them. A loaded file keeps its own container (an hour of m4a is a
/// tenth of the WAV it would decode to); anything else is copied as `.wav`,
/// which is what the hosts did.
pub const TRACK_EXTENSIONS: [&str; 10] = [
    "ogg", "wav", "m4a", "mp3", "aac", "flac", "mp4", "oga", "opus", "webm",
];

/// The audio of an imported meeting. A WAV is re-encoded with the meeting
/// sink to `audio.ogg` (a tenth of the size, and what a live meeting
/// writes); if that fails the WAV is kept as it is. Any other file is copied
/// byte for byte under its own extension: m4a/mp3 are already compressed,
/// and Opus (a Telegram voice note) cannot be decoded here to re-encode it.
/// It used to be copied as `audio.wav`, so the player read Opus as a WAV.
fn import_audio(src: &std::path::Path, dir: &std::path::Path) -> Result<PathBuf, String> {
    let ext = src
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if ext == "wav" {
        match wav_to_meeting_track(src, dir) {
            Ok(path) => return Ok(path),
            Err(e) => {
                crate::log(&format!("[Meeting] import: WAV kept as it is ({e})"));
                for leftover in ["audio.ogg", "audio.wav"] {
                    let _ = std::fs::remove_file(dir.join(leftover));
                }
            }
        }
    }
    let name = if ext.is_empty() {
        "audio".to_string()
    } else {
        format!("audio.{ext}")
    };
    let dest = dir.join(name);
    std::fs::copy(src, &dest).map_err(|e| format!("copy: {e}"))?;
    Ok(dest)
}

/// Mono, at the WAV's own rate, through `TrackSink` (Ogg/Vorbis, or WAV
/// when the encoder cannot start). Streams in blocks: the whole file is
/// never in memory.
fn wav_to_meeting_track(src: &std::path::Path, dir: &std::path::Path) -> Result<PathBuf, String> {
    let mut reader = hound::WavReader::open(src).map_err(|e| format!("open: {e}"))?;
    let spec = reader.spec();
    let channels = spec.channels as usize;
    if channels == 0 || spec.sample_rate == 0 {
        return Err(format!(
            "bad header: {channels} ch, {} Hz",
            spec.sample_rate
        ));
    }
    let samples: Box<dyn Iterator<Item = Result<f32, hound::Error>>> = match spec.sample_format {
        hound::SampleFormat::Float => Box::new(reader.samples::<f32>()),
        hound::SampleFormat::Int => {
            if !(1..=32).contains(&spec.bits_per_sample) {
                return Err(format!("{} bits", spec.bits_per_sample));
            }
            let scale = 1.0 / (1u64 << (spec.bits_per_sample - 1)) as f32;
            Box::new(
                reader
                    .samples::<i32>()
                    .map(move |s| s.map(|v| v as f32 * scale)),
            )
        }
    };
    let mut sink = TrackSink::create(dir, "audio", spec.sample_rate)?;
    let mut block: Vec<f32> = Vec::with_capacity(4096);
    let mut frame_sum = 0.0f32;
    let mut in_frame = 0usize;
    let mut frames = 0u64;
    for s in samples {
        let s = s.map_err(|e| format!("read: {e}"))?;
        frame_sum += if s.is_finite() { s } else { 0.0 };
        in_frame += 1;
        if in_frame == channels {
            block.push((frame_sum / channels as f32).clamp(-1.0, 1.0));
            frame_sum = 0.0;
            in_frame = 0;
            frames += 1;
            if block.len() == block.capacity() {
                sink.write(&block);
                block.clear();
            }
        }
    }
    sink.write(&block);
    if frames == 0 {
        let _ = sink.finalize();
        return Err("no samples".into());
    }
    sink.finalize()?;
    let path = crate::ffi::resolve_meeting_track(dir, "audio")
        .map(PathBuf::from)
        .ok_or("the encoded track is missing")?;
    assert!(path.is_file(), "import track {path:?}");
    Ok(path)
}

/// A meeting made from an audio file (a loaded file, a Telegram voice
/// note): its folder, transcript and `meta.json` in the same shape a live
/// meeting has. The hosts used to write all three themselves, with their own
/// folder names and `started_at` as a local-time string where every other
/// meeting has Unix seconds. `duration_secs` comes from the host, which
/// probes the file without decoding it. The audio copy is best-effort, as it
/// was: the transcript is what the recap needs.
pub fn import_from_file(
    meetings_root: &std::path::Path,
    source: Option<&std::path::Path>,
    transcript: &str,
    duration_secs: f64,
) -> Result<std::path::PathBuf, String> {
    let transcript = transcript.trim();
    assert!(!transcript.is_empty(), "an import needs a transcript");
    assert!(
        duration_secs.is_finite() && duration_secs >= 0.0,
        "duration {duration_secs}"
    );
    let id = uuid_v4_simple();
    let dir = meetings_root.join(&id);
    std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir: {e}"))?;
    let line = format!("[{}] [file] {}\n", format_elapsed(0), transcript);
    crate::write_atomic(&dir.join("transcripts.txt"), line.as_bytes())
        .map_err(|e| format!("transcripts.txt: {e}"))?;
    if let Some(src) = source.filter(|s| s.is_file()) {
        if let Err(e) = import_audio(src, &dir) {
            crate::log(&format!("[Meeting] import: audio copy failed: {e}"));
        }
    }
    let stem = source
        .and_then(|s| s.file_stem())
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("Imported audio");
    let now = unix_now_secs();
    update_meta(&dir, |obj| {
        obj.insert("id".into(), serde_json::Value::String(id.clone()));
        obj.insert("origin".into(), "file-load".into());
        obj.insert(
            "title".into(),
            serde_json::Value::String(format!("File: {stem}")),
        );
        obj.insert("started_at".into(), serde_json::json!(now));
        obj.insert("ended_at".into(), serde_json::json!(now));
        obj.insert("duration_secs".into(), serde_json::json!(duration_secs));
        obj.insert("chunk_count".into(), serde_json::json!(1));
        obj.insert("stage".into(), "stopped".into());
        obj.insert(
            "transcript".into(),
            serde_json::json!({ "status": "ok", "engine": "file-load" }),
        );
    });
    assert!(dir.join("meta.json").is_file(), "import wrote no meta.json");
    Ok(dir)
}

/// What became of a meeting's recap, besides `saved` (written by
/// [`save_post_process`] with the recap itself).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecapOutcome {
    /// The LLM call is running. A crash leaves it here, which is the truth.
    Pending,
    /// The call ended without a recap; `reason` says why.
    Failed,
}

/// Record a recap that is running or that failed. Only the transcript and
/// the audio were ever written for those, so the Done view could not tell
/// "no recap yet" from "the recap failed" from "recap turned off".
pub fn record_recap(meeting_dir: &std::path::Path, outcome: RecapOutcome, reason: &str) {
    // Error bodies never carry more than 200 chars (keys, PII).
    let reason: String = reason.trim().chars().take(200).collect();
    update_meta(meeting_dir, |obj| {
        let value = match outcome {
            RecapOutcome::Pending => {
                serde_json::json!({ "status": "pending", "at": unix_now_secs() })
            }
            RecapOutcome::Failed => serde_json::json!({
                "status": "failed",
                "at": unix_now_secs(),
                "reason": reason,
            }),
        };
        obj.insert("recap".into(), value);
    });
}

/// Record the Notion page a recap went to. A second send used to make a
/// second page with nothing to say the first existed: the hosts read this
/// to skip the automatic send and to name the page on a manual one.
pub fn record_notion_page(meeting_dir: &std::path::Path, page_id: &str, page_url: &str) {
    assert!(!page_id.is_empty(), "a sent page has an id");
    update_meta(meeting_dir, |obj| {
        obj.insert(
            "notion".into(),
            serde_json::json!({ "page_id": page_id, "page_url": page_url, "at": unix_now_secs() }),
        );
    });
}

/// After "Regenerate transcript": the counts and the status describe the
/// new transcript, not the one recorded live (a meeting whose live
/// transcriber failed kept saying "failed" over a good regenerated text).
pub fn record_retranscribed(meeting_dir: &std::path::Path, lines: usize, engine: &str) {
    assert!(lines > 0, "an empty regenerate writes nothing");
    update_meta(meeting_dir, |obj| {
        obj.insert("chunk_count".into(), serde_json::json!(lines));
        obj.insert(
            "transcript".into(),
            serde_json::json!({
                "status": "ok",
                "engine": engine,
                "regenerated_at": unix_now_secs(),
            }),
        );
    });
}

/// Lazy backfill: if `meta.json` has no `title` but `recap.md` exists
/// and contains a parseable first-line H1, write it. Called by the
/// UI on meeting open so old meetings recorded before this schema
/// land bring their titles forward without a batch migration.
/// Returns the title if one was written or already present.
pub fn backfill_meeting_title(meeting_dir: &std::path::Path) -> Option<String> {
    let meta_path = meeting_dir.join("meta.json");
    let existing: Option<String> = std::fs::read_to_string(&meta_path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| {
            v.get("title")
                .and_then(|t| t.as_str())
                .map(|s| s.to_string())
        });
    if let Some(t) = existing {
        if !t.is_empty() {
            return Some(t);
        }
    }
    let recap = std::fs::read_to_string(meeting_dir.join("recap.md")).ok()?;
    let title = parse_recap_title(&recap)?;
    update_meeting_meta_title(meeting_dir, &title);
    Some(title)
}

/// Scan the meetings dir for sessions with a leftover `.recording`
/// marker. These are the crash-recoverable orphans the UI surfaces
/// at startup. Returns a JSON array of metadata so the C#/Swift host
/// can populate a "Recover meeting" prompt without needing its own
/// directory parser.
pub fn list_orphans() -> Vec<serde_json::Value> {
    let Some(base) = crate::meetings_dir() else {
        return Vec::new();
    };
    let Ok(rd) = std::fs::read_dir(&base) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let marker = dir.join(".recording");
        if !marker.exists() {
            continue;
        }
        // Best-effort: read meta.json + transcripts.txt size.
        let meta_str = std::fs::read_to_string(dir.join("meta.json")).unwrap_or_default();
        let meta_json: serde_json::Value =
            serde_json::from_str(&meta_str).unwrap_or(serde_json::Value::Null);
        let transcript_size = std::fs::metadata(dir.join("transcripts.txt"))
            .map(|m| m.len())
            .unwrap_or(0);
        out.push(serde_json::json!({
            "id": dir.file_name().and_then(|n| n.to_str()).unwrap_or(""),
            "dir": dir.to_string_lossy(),
            "meta": meta_json,
            "transcript_size_bytes": transcript_size,
        }));
    }
    out
}

/// Meetings a crash or a forced quit left with the `.recording` marker: their
/// audio is on disk up to the last page written, and nothing ever offered it
/// back (`list_orphans` had no caller). Marks each `interrupted` in
/// meta.json, with a transcript status of `unknown` unless the stop got as
/// far as writing one, and removes the marker so it is reported once.
/// `live` is the meeting recording now, whose marker is real.
pub fn recover_interrupted(live: Option<&std::path::Path>) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    for orphan in list_orphans() {
        let Some(dir) = orphan["dir"].as_str().map(std::path::PathBuf::from) else {
            continue;
        };
        if live.is_some_and(|l| l == dir.as_path()) {
            continue;
        }
        let marker = dir.join(".recording");
        let ended = std::fs::metadata(&marker)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs_f64());
        update_meta(&dir, |obj| {
            obj.insert("stage".into(), "interrupted".into());
            obj.entry("transcript")
                .or_insert_with(|| serde_json::json!({ "status": "unknown" }));
            if let Some(ended) = ended {
                obj.entry("ended_at").or_insert(serde_json::json!(ended));
            }
        });
        if let Err(e) = std::fs::remove_file(&marker) {
            crate::log(&format!("[Meeting] interrupted marker not removed: {e}"));
            continue;
        }
        crate::log(&format!(
            "[Meeting] interrupted meeting recovered ({} bytes of transcript)",
            orphan["transcript_size_bytes"].as_u64().unwrap_or(0)
        ));
        out.push(serde_json::json!({
            "id": orphan["id"],
            "dir": orphan["dir"],
            "transcript_size_bytes": orphan["transcript_size_bytes"],
        }));
    }
    out
}

#[cfg(test)]
mod meta_schema {
    use super::*;

    fn tmp_meeting() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("dimmy-meta-{}", uuid_v4_simple()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn read(d: &std::path::Path) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(d.join("meta.json")).unwrap()).unwrap()
    }

    #[test]
    fn every_core_write_stamps_the_schema_and_keeps_other_fields() {
        let d = tmp_meeting();
        std::fs::write(d.join("meta.json"), r#"{"started_at": 12.5, "title": "x"}"#).unwrap();
        update_meta(&d, |o| {
            o.insert("stage".into(), "stopped".into());
        });
        let v = read(&d);
        assert_eq!(v["schema"], META_SCHEMA);
        assert_eq!(v["started_at"], 12.5);
        assert_eq!(v["title"], "x");
        assert_eq!(v["stage"], "stopped");
        // No temp file left behind by the atomic write.
        let left: Vec<_> = std::fs::read_dir(&d)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(left.is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_saved_recap_is_recorded_not_guessed_from_files() {
        let d = tmp_meeting();
        std::fs::write(d.join("meta.json"), r#"{"started_at": 1.0}"#).unwrap();
        save_post_process(&d, "# Weekly sync\n\nText", "", None, None).unwrap();
        let v = read(&d);
        assert_eq!(v["stage"], "recapped");
        assert_eq!(v["recap"]["status"], "saved");
        assert_eq!(v["title"], "Weekly sync");
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[cfg(test)]
mod buffer_reclaim {
    //! The capture buffer must not hold audio that is already on disk.
    //!
    //! Measured 2026-09-04 over a real 22-minute meeting: the buffer grew
    //! 0.366 MiB/s from the first sample to the last, reaching 459 MiB, and
    //! nothing ever freed it — 1.3 GiB at an hour, 2.6 GiB at two. Every
    //! byte of it was already written to the Ogg files.
    //!
    //! Reclaiming it means moving a floor that TWO cursors index against,
    //! and the next chunk read starts BEFORE `last_processed` by the
    //! overlap. Drop too much and whisper gets a window that starts
    //! mid-sentence; drop too little and the leak stays. These pin the
    //! boundary from both sides.
    use super::*;

    const OVERLAP: usize = 24_000; // 500 ms at 48 kHz
    const THRESH: usize = DRAIN_THRESHOLD_SAMPLES;

    #[test]
    fn nothing_is_reclaimed_before_the_threshold() {
        // Draining is a memmove under the capture lock. Doing it on every
        // tick would pay that cost constantly to reclaim a few hundred KB.
        assert_eq!(drainable_samples(1_000, 1_000, OVERLAP, THRESH), 0);
        assert_eq!(drainable_samples(THRESH - 1, THRESH - 1, 0, THRESH), 0);
    }

    #[test]
    fn never_reclaims_past_what_the_writer_has_written() {
        // The transcriber can run AHEAD of the writer when a window is
        // extracted before the tick's write completes. Audio that is not yet
        // on disk must never be dropped — that is the whole invariant.
        let written = THRESH;
        let processed = THRESH * 5;
        assert_eq!(
            drainable_samples(written, processed, OVERLAP, THRESH),
            written,
            "the floor must be the WRITER, not the transcriber"
        );
    }

    #[test]
    fn never_reclaims_the_overlap_the_next_window_needs() {
        // The next chunk starts at `last_processed - overlap`. Reclaiming
        // into that range would shift the buffer under a read that has not
        // happened yet, and the chunk would begin mid-word.
        let processed = THRESH * 2;
        let got = drainable_samples(usize::MAX, processed, OVERLAP, THRESH);
        assert_eq!(got, processed - OVERLAP);
        assert!(got < processed, "the overlap must survive the drain");
    }

    #[test]
    fn a_transcriber_that_has_not_started_blocks_reclaim() {
        // Before the first chunk, `last_processed` is 0: nothing is safe to
        // drop however much the writer has written. Underflowing here would
        // wrap to a colossal count and drain the entire buffer.
        assert_eq!(drainable_samples(THRESH * 10, 0, OVERLAP, THRESH), 0);
        assert_eq!(
            drainable_samples(THRESH * 10, OVERLAP / 2, OVERLAP, THRESH),
            0
        );
    }

    #[test]
    fn the_buffer_stays_bounded_across_a_long_meeting() {
        // Simulate two hours at 48 kHz with a transcriber one chunk behind,
        // draining exactly as the worker does. Without reclaim this reaches
        // 345.6 M samples (2.6 GiB per track); the point is that it does not.
        let chunk = 48_000 * 15;
        let mut buffer_len = 0usize;
        let mut written = 0usize;
        let mut processed = 0usize;
        let mut peak = 0usize;

        for tick in 1..=(2 * 60 * 60 * 10) {
            buffer_len += 4_800; // 100 ms of capture per tick
            written = buffer_len;
            if buffer_len >= processed + chunk {
                processed += chunk;
            }
            let drop_n = drainable_samples(written, processed, OVERLAP, DRAIN_THRESHOLD_SAMPLES);
            if drop_n > 0 {
                buffer_len -= drop_n;
                written -= drop_n;
                processed -= drop_n;
            }
            peak = peak.max(buffer_len);
            assert!(
                written <= buffer_len && processed <= buffer_len,
                "cursors escaped the buffer at tick {tick}"
            );
        }

        let peak_mib = peak as f64 * 8.0 / (1024.0 * 1024.0);
        assert!(
            peak_mib < 40.0,
            "buffer peaked at {peak_mib:.0} MiB over two hours — reclaim is not working"
        );
    }

    #[test]
    fn cursors_stay_consistent_when_the_transcriber_falls_far_behind() {
        // The measured case: whisper at 1.8x realtime, windows dropped. The
        // transcriber lags badly, so little can be reclaimed and the buffer
        // grows — that is CORRECT, the audio is still needed. What must not
        // happen is a cursor going negative or past the end.
        let mut buffer_len = 0usize;
        let mut written = 0usize;
        let mut processed = 0usize;

        for _ in 0..(30 * 60 * 10) {
            buffer_len += 4_800;
            written = buffer_len;
            // Transcriber advances at one third of realtime.
            if buffer_len >= processed * 3 + 48_000 * 15 {
                processed += 48_000 * 5;
            }
            let drop_n = drainable_samples(written, processed, OVERLAP, DRAIN_THRESHOLD_SAMPLES);
            assert!(drop_n <= written, "would drop audio that is not on disk");
            assert!(
                drop_n <= processed.saturating_sub(OVERLAP),
                "would drop the next window's overlap"
            );
            if drop_n > 0 {
                buffer_len -= drop_n;
                written -= drop_n;
                processed -= drop_n;
            }
        }
    }
}

#[cfg(test)]
mod encoding_is_not_the_bottleneck {
    //! What the three track sinks actually cost the capture thread.
    //!
    //! Encoding looks like the kind of work THE AUDIO RULE says to move off
    //! the capture loop, and it was proposed for exactly that reason. It is
    //! not: the encode IS the write. Moving it would put a queue and a fourth
    //! thread between captured audio and the disk, which is the thing the rule
    //! forbids -- and it would buy whatever this test reports.
    //!
    //! So this measures rather than argues, and then stays as the guard: it is
    //! also what fails if someone raises the Vorbis quality target, which is a
    //! one-character edit with a cost nobody would otherwise see.

    use super::*;
    use std::time::Instant;

    /// Generous on purpose. Measured at 5% of realtime in a debug build on a
    /// 2026 laptop; the bound is set five times higher because the claim being
    /// defended is "encoding is not why a meeting falls behind", which a loose
    /// bound settles just as well, and a tight one would only fail on a loaded
    /// CI runner. What it still catches is the change that matters: raising
    /// the Vorbis quality target is one character and has no other alarm.
    const BUDGET_FRACTION: f64 = 0.25;

    #[test]
    fn three_tracks_cost_a_small_fraction_of_the_audio_they_encode() {
        let dir = std::env::temp_dir().join(format!(
            "dimmy-encode-cost-{}",
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");

        let rate = 48_000u32;
        let secs = 60u32;
        // Speech-ish rather than silence: a Vorbis encoder is much cheaper on
        // a flat signal, and measuring silence would prove nothing.
        let total = (rate * secs) as usize;
        let window: Vec<f32> = (0..rate as usize)
            .map(|i| {
                let t = i as f32 / rate as f32;
                0.4 * (2.0 * std::f32::consts::PI * 220.0 * t).sin()
                    + 0.2 * (2.0 * std::f32::consts::PI * 1_400.0 * t).sin()
            })
            .collect();

        let mut sinks: Vec<TrackSink> = ["mix", "mic", "system"]
            .iter()
            .map(|base| TrackSink::create(&dir, base, rate).expect("sink"))
            .collect();

        let t0 = Instant::now();
        for _ in 0..secs {
            for s in sinks.iter_mut() {
                s.write(&window);
            }
        }
        for s in sinks.iter_mut() {
            s.flush();
        }
        let elapsed = t0.elapsed().as_secs_f64();
        for s in sinks.drain(..) {
            let _ = s.finalize();
        }
        let _ = std::fs::remove_dir_all(&dir);

        let audio_secs = total as f64 / rate as f64;
        let fraction = elapsed / audio_secs;
        println!(
            "3 tracks x {audio_secs:.0}s encoded in {elapsed:.3}s = {:.2}% of realtime",
            fraction * 100.0
        );
        assert!(
            fraction < BUDGET_FRACTION,
            "encoding three tracks took {:.1}% of realtime ({elapsed:.3}s for {audio_secs:.0}s).              Above {:.0}% it stops being free on the capture thread, and the sinks need              rethinking -- read docs/dev/meeting-audio-durability.md before moving them.",
            fraction * 100.0,
            BUDGET_FRACTION * 100.0
        );
    }
}

#[cfg(test)]
mod nemotron_track_fallback {
    use super::{speaker_pass_after_stop, with_or_without_speakers, GpuWatch, SpeakerLoad};
    use crate::hardware::NvidiaReading;

    fn reading(clock_mhz: f64) -> NvidiaReading {
        NvidiaReading {
            use_pct: 99.0,
            clock_mhz,
            max_clock_mhz: 2100.0,
            limit_w: Some(20.0),
            default_limit_w: Some(35.0),
            power_capped: true,
        }
    }

    #[test]
    fn a_slowed_gpu_is_reported_once_after_two_readings_in_a_row() {
        let mut watch = GpuWatch {
            last_check: std::time::Instant::now(),
            slowed_readings: 0,
            told: false,
        };
        assert!(!watch.observe(&reading(300.0)));
        assert!(
            !watch.observe(&reading(1800.0)),
            "a good reading starts over"
        );
        assert!(!watch.observe(&reading(300.0)));
        assert!(watch.observe(&reading(300.0)));
        assert!(!watch.observe(&reading(300.0)), "once per meeting");
    }

    #[test]
    fn a_passing_peak_leaves_the_speakers_on_a_gpu() {
        let mut load = SpeakerLoad::for_engine(true);
        // The 51-minute meeting: 0.35, then ten seconds of heavy windows.
        for _ in 0..600 {
            load.observe(0.35);
        }
        for _ in 0..20 {
            load.observe(1.9);
        }
        assert!(!load.overloaded(), "load {}", load.value);
    }

    #[test]
    fn a_gpu_that_really_falls_behind_still_drops_them() {
        let mut load = SpeakerLoad::for_engine(true);
        for _ in 0..360 {
            load.observe(1.3);
        }
        assert!(load.overloaded(), "load {}", load.value);
    }

    #[test]
    fn a_cpu_drops_them_early() {
        let mut load = SpeakerLoad::for_engine(false);
        for _ in 0..60 {
            load.observe(1.1);
        }
        assert!(load.overloaded(), "load {}", load.value);
    }

    #[test]
    fn a_long_nemotron_meeting_does_not_start_the_pass_by_itself() {
        assert!(!speaker_pass_after_stop(false, "nemotron", 3054.0));
        assert!(speaker_pass_after_stop(false, "nemotron", 120.0));
        assert!(!speaker_pass_after_stop(true, "nemotron", 120.0));
        assert!(speaker_pass_after_stop(false, "whisper", 3054.0));
    }

    #[test]
    fn a_track_refused_with_speakers_opens_without_them() {
        let opened = with_or_without_speakers(true, |speakers| (!speakers).then_some("text only"));
        assert_eq!(opened, Some("text only"));
    }

    #[test]
    fn a_track_that_fits_keeps_its_speakers() {
        assert_eq!(with_or_without_speakers(true, Some), Some(true));
    }

    #[test]
    fn no_memory_at_all_means_no_track_and_one_attempt_without_speakers() {
        let attempts = std::cell::Cell::new(0);
        let opened = with_or_without_speakers(false, |_| {
            attempts.set(attempts.get() + 1);
            None::<()>
        });
        assert_eq!(opened, None);
        assert_eq!(attempts.get(), 1);
    }
}

#[cfg(test)]
mod capture_ratio_report {
    use super::*;

    const RATE: u32 = 48_000;

    fn secs(s: f64) -> i64 {
        (s * RATE as f64) as i64
    }

    #[test]
    fn a_healthy_meeting_is_whole_on_both_sources() {
        let c = Captured {
            written: secs(58.5) as usize,
            mic: secs(58.5),
            system: secs(58.0),
            mic_open_ms: Some(1_500),
            system_open_ms: Some(1_700),
        };
        let r = capture_ratio(&c, RATE, 60.0).unwrap();
        assert!((r.ratio - 1.0).abs() < 1e-6);
        assert_eq!(
            (r.mic_pct, r.system_pct, r.mic_open),
            (100, 100, "1000_2000")
        );
    }

    /// RUST-18: a 20 s meeting whose devices took 1.5 s to open is complete.
    #[test]
    fn the_time_the_devices_need_to_open_is_not_lost_audio() {
        let c = Captured {
            written: secs(18.5) as usize,
            mic: secs(18.5),
            system: 0,
            mic_open_ms: Some(1_500),
            system_open_ms: None,
        };
        let r = capture_ratio(&c, RATE, 20.0).unwrap();
        assert!(r.ratio > 0.99, "{r:?}");
        assert_eq!(r.system_pct, 0);
    }

    /// RUST-29: no mic, and a tap that came late and paused.
    #[test]
    fn a_mic_that_never_opened_is_not_hidden_by_a_late_system_track() {
        let c = Captured {
            written: secs(30.0) as usize,
            mic: 0,
            system: secs(30.0),
            mic_open_ms: None,
            system_open_ms: Some(30_000),
        };
        let r = capture_ratio(&c, RATE, 60.0).unwrap();
        assert!((r.ratio - 0.5).abs() < 1e-6, "{r:?}");
        assert_eq!((r.mic_pct, r.system_pct, r.mic_open), (0, 50, "never"));
    }

    /// A mic that fails to open keeps the loopback waiting too.
    #[test]
    fn devices_that_opened_after_40_s_are_not_a_whole_meeting() {
        let c = Captured {
            written: secs(20.0) as usize,
            mic: secs(20.0),
            system: secs(20.0),
            mic_open_ms: Some(40_000),
            system_open_ms: Some(40_000),
        };
        let r = capture_ratio(&c, RATE, 60.0).unwrap();
        assert!(r.ratio < 0.4, "{r:?}");
    }

    #[test]
    fn a_silent_meeting_and_a_short_one() {
        let r = capture_ratio(&Captured::default(), RATE, 60.0).unwrap();
        assert_eq!(
            (r.ratio, r.mic_pct, r.system_pct, r.mic_open),
            (0.0, 0, 0, "never")
        );
        assert_eq!(capture_ratio(&Captured::default(), RATE, 5.0), None);
    }
}

#[cfg(test)]
mod a_slow_mic_never_throttles_the_recording {
    //! 2026-11-05: the mic of a Bluetooth headset, muted from the keyboard,
    //! delivered about a quarter of real time for most of a 65-minute call.
    //! The writer advances on the mic, so the system track (the call itself,
    //! arriving fine through the loopback) was written at the mic's pace:
    //! 950 s of 3917 s reached the disk, the rest sat in RAM until stop.
    use super::*;
    use serial_test::serial;

    const RATE: usize = 48_000;
    const TOL: usize = RATE * MIC_LAG_TOLERANCE_SECS;

    #[test]
    fn a_mic_on_time_is_never_padded() {
        let p = RATE * 60;
        assert_eq!(mic_lag_padding(p, p, TOL), 0);
        assert_eq!(mic_lag_padding(p, p + RATE / 10, TOL), 0, "callback jitter");
        assert_eq!(
            mic_lag_padding(p, p + TOL, TOL),
            0,
            "exactly at the tolerance"
        );
        assert_eq!(
            mic_lag_padding(p + RATE, p, TOL),
            0,
            "a mic ahead is align_secondary's case, not this one"
        );
    }

    #[test]
    fn a_mic_past_the_tolerance_is_brought_level() {
        let p = RATE * 10;
        assert_eq!(mic_lag_padding(p, p + TOL + 1, TOL), TOL + 1);
        assert_eq!(mic_lag_padding(0, RATE * 30, TOL), RATE * 30);
    }

    #[test]
    fn at_stop_no_captured_system_sample_is_left_behind() {
        assert_eq!(mic_lag_padding(100, 4_900, 0), 4_800);
        assert_eq!(mic_lag_padding(100, 100, 0), 0);
    }

    /// Samples and their rate.
    type Track = (Vec<f32>, f64);

    /// A finished track, whichever sink wrote it.
    fn track_pcm(dir: &std::path::Path, base: &str) -> Track {
        for ext in ["ogg", "wav"] {
            let p = dir.join(format!("{base}.{ext}"));
            if p.is_file() {
                // Ogg on Windows/macOS, WAV on Linux: hound for the WAV.
                let (pcm, rate) = crate::ffi::decode_audio_any(&p.to_string_lossy())
                    .unwrap_or_else(|e| panic!("decode {}: {e}", p.display()));
                return (pcm, rate as f64);
            }
        }
        panic!("no {base} track in {}", dir.display());
    }

    fn start_mix(
        primary: &Arc<Mutex<Vec<f32>>>,
        secondary: &Arc<Mutex<Vec<f32>>>,
        chunk_secs: f32,
    ) -> MeetingSession {
        // The transcription thread reads app state (the custom dictionary).
        crate::ffi::tests::ensure_test_state();
        let stt = SttSnapshot {
            mode: "cloud".to_string(),
            api_url: "https://test.invalid/".to_string(),
            api_model: "x".to_string(),
            api_key: Some("x".to_string()),
            prompt: String::new(),
            local_model: String::new(),
            local_backend: "whisper".to_string(),
            language: "en".to_string(),
            chunk_secs: Some(chunk_secs),
            preprocessing_enabled: true,
            speaker_labels: false,
        };
        MeetingSession::start(
            primary.clone(),
            secondary.clone(),
            RATE as u32,
            RATE as u32,
            crate::audio::AudioSource::Mix,
            stt,
        )
        .expect("meeting start")
    }

    /// Run the real worker for `secs` of wall clock. The system track gets a
    /// 10 ms block every 10 ms, as a loopback does; the mic gets one full
    /// block (so the meeting clocks on it, as it does with a real mic) and
    /// then `mic_fraction` of each block. Returns (system s, mic s) on disk.
    fn record(secs: f64, mic_fraction: f64) -> (f64, f64) {
        let block = RATE / 100;
        let mic_block = (block as f64 * mic_fraction) as usize;
        let ((system, s_rate), (mic, m_rate)) = record_mic(secs, |sent| {
            vec![0.0; if sent == 0 { block } else { mic_block }]
        });
        (system.len() as f64 / s_rate, mic.len() as f64 / m_rate)
    }

    /// `record` with the mic's samples for each 10 ms block, returning the
    /// (system, mic) tracks on disk.
    fn record_mic(secs: f64, mic: impl Fn(u64) -> Vec<f32>) -> (Track, Track) {
        let primary: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
        let secondary: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
        let session = start_mix(&primary, &secondary, 60.0);

        let t0 = Instant::now();
        let mut sent: u64 = 0;
        while t0.elapsed().as_secs_f64() < secs {
            let due = Duration::from_millis(sent * 10);
            let now = t0.elapsed();
            if now < due {
                thread::sleep(due - now);
                continue;
            }
            secondary.lock().unwrap().extend(tone(sent));
            primary.lock().unwrap().extend(mic(sent));
            sent += 1;
        }
        let result = session.stop();
        let out = (
            track_pcm(&result.dir, "audio_system"),
            track_pcm(&result.dir, "audio_mic"),
        );
        let _ = std::fs::remove_dir_all(&result.dir);
        out
    }

    /// (mic, system) seconds the last meeting's sources delivered.
    fn delivered() -> (f64, f64, Captured) {
        let c = LAST_CAPTURED
            .lock()
            .unwrap()
            .take()
            .expect("a meeting ended");
        (c.mic as f64 / RATE as f64, c.system as f64 / RATE as f64, c)
    }

    /// The `n`th 10 ms block of a steady tone.
    fn tone(n: u64) -> Vec<f32> {
        let block = RATE / 100;
        let from = n as usize * block;
        (from..from + block)
            .map(|i| (i as f32 * 0.0575).sin() * 0.3)
            .collect()
    }

    /// A mic whose first open failed is reopened 2 s later or more
    /// (`audio.rs::OpenRetry`), after the no-mic latch. Nothing it then
    /// delivered was written: the clock stayed on the system track and read
    /// the mic at positions its buffer never reached.
    #[test]
    #[serial]
    fn a_mic_that_opens_after_the_no_mic_latch_is_recorded_where_it_was_spoken() {
        let ((system, s_rate), (mic, rate)) =
            record_mic(6.0, |sent| if sent < 300 { Vec::new() } else { tone(sent) });
        assert!(system.len() as f64 / s_rate >= 5.4, "the call is complete");
        let loud = |from: f64, to: f64| {
            let w = &mic[(from * rate) as usize..(to * rate) as usize];
            w.iter().filter(|s| s.abs() > 0.05).count() as f64 / w.len() as f64
        };
        assert!(loud(0.0, 2.7) < 0.01, "silence until the mic opened");
        assert!(
            loud(3.3, 5.3) > 0.5,
            "the mic opened at 3 s and its track is silent: {:.3}",
            loud(3.3, 5.3)
        );
        let (mic, system, c) = delivered();
        assert!((mic - 3.0).abs() < 0.3, "mic delivered {mic:.2}s");
        assert!((system - 6.0).abs() < 0.3, "system delivered {system:.2}s");
        assert!((2_900..3_500).contains(&c.mic_open_ms.unwrap()), "{c:?}");
        assert!(c.system_open_ms.unwrap() < 500, "{c:?}");
    }

    /// Fed faster than real time: the worker only reads the buffers.
    #[test]
    #[serial]
    fn a_meeting_without_a_mic_frees_what_it_has_written() {
        let primary: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
        let secondary: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
        let session = start_mix(&primary, &secondary, 5.0);
        let fed = RATE * 40;
        secondary.lock().unwrap().resize(fed, 0.1);
        thread::sleep(Duration::from_secs(3));
        let held = secondary.lock().unwrap().len();
        let result = session.stop();
        let (system, rate) = track_pcm(&result.dir, "audio_system");
        let _ = std::fs::remove_dir_all(&result.dir);
        assert!(held < fed / 2, "{held} of {fed} samples still in RAM");
        assert!((system.len() as f64 / rate - 40.0).abs() < 0.1);
        let (_, _, c) = delivered();
        assert_eq!((c.mic, c.system, c.mic_open_ms), (0, fed as i64, None));
    }

    /// Both directions of padding, across the reclaim of the buffers.
    #[test]
    #[serial]
    fn silence_dimmy_adds_is_not_counted_as_delivered() {
        let primary: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
        let secondary: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
        let session = start_mix(&primary, &secondary, 5.0);
        let feed = |b: &Arc<Mutex<Vec<f32>>>, secs: usize| {
            b.lock().unwrap().extend(vec![0.1; RATE * secs]);
            thread::sleep(Duration::from_millis(700));
        };
        feed(&primary, 20); // the system track is padded by 20 s
        feed(&secondary, 15); // the mic by 15 s
        feed(&primary, 4);
        assert!(primary.lock().unwrap().len() < RATE * 39, "reclaimed");
        let result = session.stop();
        let _ = std::fs::remove_dir_all(&result.dir);
        let (mic, system, c) = delivered();
        assert_eq!((mic, system), (24.0, 15.0), "{c:?}");
        assert_eq!(c.written, RATE * 39);
    }

    /// 2026-11-09: a meeting whose transcriber never produced text left a
    /// folder identical to a silent one, and the host blamed the VAD. A
    /// failing engine must now say so, live and in meta.json.
    #[test]
    #[serial]
    fn a_failing_transcriber_is_announced_and_recorded_as_failed_not_silent() {
        crate::ffi::tests::ensure_test_state();
        crate::ffi::tests::reset_event_capture();
        let stt = SttSnapshot {
            mode: "cloud".to_string(),
            api_url: "https://test.invalid/".to_string(),
            api_model: "x".to_string(),
            api_key: Some("x".to_string()),
            prompt: String::new(),
            local_model: String::new(),
            local_backend: "whisper".to_string(),
            language: "en".to_string(),
            chunk_secs: Some(5.0),
            preprocessing_enabled: false,
            speaker_labels: false,
        };
        let primary: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
        let secondary: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
        let session = MeetingSession::start(
            primary.clone(),
            secondary.clone(),
            RATE as u32,
            RATE as u32,
            crate::audio::AudioSource::Mix,
            stt,
        )
        .expect("meeting start");
        // Two full windows of speech-loud tone, delivered in real time.
        let block = RATE / 100;
        let t0 = Instant::now();
        let mut sent: u64 = 0;
        let mut phase = 0usize;
        while t0.elapsed().as_secs_f64() < 11.0 {
            let due = Duration::from_millis(sent * 10);
            let now = t0.elapsed();
            if now < due {
                thread::sleep(due - now);
                continue;
            }
            let tone: Vec<f32> = (phase..phase + block)
                .map(|i| (i as f32 * 0.0575).sin() * 0.3)
                .collect();
            phase += block;
            primary.lock().unwrap().extend_from_slice(&tone);
            secondary.lock().unwrap().extend_from_slice(&tone);
            sent += 1;
        }
        let result = session.stop();
        let events = crate::ffi::tests::drain_event_capture();

        let meta: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(result.dir.join("meta.json")).unwrap())
                .unwrap();
        let _ = std::fs::remove_dir_all(&result.dir);
        assert_eq!(meta["transcript"]["status"], "failed", "meta: {meta}");
        assert_eq!(meta["transcript"]["reason"], "network", "meta: {meta}");
        assert_eq!(meta["transcript"]["windows_text"], 0);
        assert_eq!(meta["transcript"]["engine"], "cloud");
        let unavailable: Vec<_> = events
            .iter()
            .filter(|e| e.contains("\"event\":\"meeting_transcription_unavailable\""))
            .collect();
        assert_eq!(unavailable.len(), 1, "told once: {events:?}");
        assert!(unavailable[0].contains("\"reason\":\"network\""));
        assert!(unavailable[0].contains("\"engine\":\"cloud\""));
    }

    #[test]
    #[serial]
    fn a_muted_mic_at_a_quarter_of_real_time_still_records_the_whole_call() {
        let secs = 5.0;
        let (system, mic) = record(secs, 0.25);
        assert!(
            system >= secs * 0.9,
            "system track {system:.2}s of a {secs}s call: the mic's pace throttled the recording"
        );
        assert!(
            (mic - system).abs() < 0.1,
            "tracks out of lockstep: mic {mic:.2}s, system {system:.2}s"
        );
        let (mic, system, _) = delivered();
        assert!((mic - secs * 0.25).abs() < 0.2, "mic delivered {mic:.2}s");
        assert!((system - secs).abs() < 0.2, "system delivered {system:.2}s");
    }

    #[test]
    #[serial]
    fn a_mic_that_stops_delivering_still_records_the_whole_call() {
        let secs = 5.0;
        let (system, _) = record(secs, 0.0);
        assert!(
            system >= secs * 0.9,
            "system track {system:.2}s of a {secs}s call after the mic went silent"
        );
    }

    #[test]
    #[serial]
    fn a_healthy_mic_records_exactly_as_before() {
        let secs = 5.0;
        let (system, mic) = record(secs, 1.0);
        assert!(system >= secs * 0.9, "system track {system:.2}s of {secs}s");
        assert!(
            (mic - system).abs() < 0.1,
            "mic {mic:.2}s vs system {system:.2}s"
        );
    }
}

#[cfg(test)]
mod audio_never_blocked {
    //! The rule: nothing may stand between captured audio and the disk.
    //!
    //! These drive the real handoff primitive the capture worker uses —
    //! `sync_channel(STT_QUEUE_DEPTH)` + `try_send` — against a consumer
    //! that is slow, wedged, or dead. What is pinned is that the producer
    //! keeps going at full speed in every case. A 34-minute meeting once
    //! produced an 11-minute file because the two shared a thread
    //! (2026-09-02); the split is the fix and this is its proof.
    use super::*;
    use std::sync::mpsc::TrySendError;

    /// The queue must be bounded, or a slow transcriber becomes a memory
    /// leak instead of a dropped window.
    #[test]
    fn the_queue_is_bounded_and_small() {
        assert!(
            STT_QUEUE_DEPTH > 0 && STT_QUEUE_DEPTH <= 8,
            "queue depth {} is outside the range that bounds memory while \
             absorbing a slow patch",
            STT_QUEUE_DEPTH
        );
    }

    /// Persisting the stats rewrites config.json under every config lock:
    /// disk I/O and other threads' locks, inside the loop that may never
    /// wait. On a machine busy loading a large model the write alone can
    /// take seconds. The seconds a window covers travel with the window to
    /// the transcription thread instead, which may block.
    #[test]
    fn the_capture_loop_never_persists_the_config() {
        let src = include_str!("meeting.rs");
        let start = src.find("fn worker_loop(").expect("worker_loop");
        let end = start + src[start..].find("ORDER MATTERS").expect("end of the loop");
        assert!(
            !src[start..end].contains("update_stats("),
            "the capture loop writes config.json again"
        );
    }

    /// `emit_event` runs the host's callback under a mutex and
    /// `telemetry::track` takes locks and may queue I/O: either can wait,
    /// so neither may run inside the capture loop.
    #[test]
    fn the_capture_loop_never_calls_the_host_or_telemetry() {
        let src = include_str!("meeting.rs");
        let start = src.find("fn worker_loop(").expect("worker_loop");
        let end = start + src[start..].find("ORDER MATTERS").expect("end of the loop");
        for call in [
            "emit_event(",
            "telemetry::track(",
            "telemetry::report(",
            "report_chunk_error(",
        ] {
            assert!(
                !src[start..end].contains(call),
                "the capture loop calls {call} again"
            );
        }
    }

    #[test]
    fn a_wedged_consumer_never_blocks_the_producer() {
        // Consumer takes one job then wedges forever, exactly like a
        // whisper call that does not return.
        let (tx, rx) = std::sync::mpsc::sync_channel::<u32>(STT_QUEUE_DEPTH);
        let wedged = thread::spawn(move || {
            let _first = rx.recv();
            thread::sleep(Duration::from_secs(30));
        });

        // The producer's whole meeting: 500 windows, no blocking allowed.
        let started = Instant::now();
        let mut sent = 0u32;
        let mut dropped = 0u32;
        for i in 0..500 {
            match tx.try_send(i) {
                Ok(()) => sent += 1,
                Err(TrySendError::Full(_)) => dropped += 1,
                Err(TrySendError::Disconnected(_)) => break,
            }
        }
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_secs(1),
            "the producer stalled for {:?} behind a wedged consumer — this is \
             precisely the coupling that lost 23 minutes of a real meeting",
            elapsed
        );
        assert_eq!(sent + dropped, 500, "every window was accounted for");
        assert!(dropped > 0, "a wedged consumer must cause drops, not waits");
        drop(tx);
        let _ = wedged.join();
    }

    #[test]
    fn a_dead_consumer_never_blocks_the_producer() {
        // Transcriber thread panicked or exited: the producer must notice
        // and carry on recording, not die with it.
        let (tx, rx) = std::sync::mpsc::sync_channel::<u32>(STT_QUEUE_DEPTH);
        drop(rx);

        let started = Instant::now();
        let mut disconnected = 0;
        for i in 0..500 {
            if let Err(TrySendError::Disconnected(_)) = tx.try_send(i) {
                disconnected += 1;
            }
        }
        assert_eq!(disconnected, 500, "every send reported the dead consumer");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "a dead consumer must not slow the producer down"
        );
    }

    #[test]
    fn a_consumer_that_keeps_up_loses_nothing() {
        // The happy path must be unchanged: when the machine can transcribe
        // as fast as it records, every window is delivered, in order.
        //
        // The consumer ACKS each item and the producer waits for it, so
        // "keeping up" is guaranteed rather than hoped for. The first
        // version slept 1 ms between sends and trusted the scheduler to
        // drain in time; on a loaded machine it did not, and the test failed
        // for a reason that had nothing to do with the code under test
        // (2026-09-04). A test whose pass depends on thread timing tells you
        // about the machine, not the program.
        let (tx, rx) = std::sync::mpsc::sync_channel::<u32>(STT_QUEUE_DEPTH);
        let (ack_tx, ack_rx) = std::sync::mpsc::channel::<()>();
        let consumer = thread::spawn(move || {
            let mut seen = Vec::new();
            while let Ok(v) = rx.recv() {
                seen.push(v);
                let _ = ack_tx.send(());
            }
            seen
        });

        let mut dropped = 0;
        for i in 0..200 {
            if tx.try_send(i).is_err() {
                dropped += 1;
                continue;
            }
            // Block until this item has been consumed: the queue is provably
            // empty again before the next send.
            ack_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("consumer acked");
        }
        drop(tx);
        let seen = consumer.join().expect("consumer joined");

        assert_eq!(dropped, 0, "a consumer that keeps up must lose nothing");
        assert_eq!(seen.len(), 200);
        assert!(
            seen.windows(2).all(|w| w[0] < w[1]),
            "windows must arrive in capture order"
        );
    }

    #[test]
    fn dropping_the_sender_ends_the_consumer() {
        // How stop() unblocks the transcriber: drop the sender, the queue
        // drains, `recv()` returns Err, the thread exits on its own. If this
        // ever stops holding, stop() would rely entirely on its join timeout.
        let (tx, rx) = std::sync::mpsc::sync_channel::<u32>(STT_QUEUE_DEPTH);
        let consumer = thread::spawn(move || {
            let mut n = 0;
            while rx.recv().is_ok() {
                n += 1;
            }
            n
        });
        for i in 0..STT_QUEUE_DEPTH as u32 {
            let _ = tx.try_send(i);
        }
        drop(tx);
        match join_bounded(consumer, Duration::from_secs(5)) {
            BoundedJoin::Done(n) => assert_eq!(n, STT_QUEUE_DEPTH),
            other => panic!(
                "consumer did not exit after the sender dropped: {:?}",
                other
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_meeting_named_by_its_recap_is_not_renamed_by_an_invite() {
        // The calendar link names a meeting after the invite, which is the
        // only way a meeting with no recap gets a name at all. But a recap
        // heading is derived from what was actually said and outranks the
        // invite subject, so confirming an event afterwards must not
        // clobber it.
        let dir = std::env::temp_dir().join(format!("dimmy-title-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");

        let meta = dir.join("meta.json");
        let _ = std::fs::remove_file(&meta);
        assert!(!super::meeting_has_title(&dir), "no meta.json at all");

        std::fs::write(&meta, r#"{"id":"x"}"#).expect("write");
        assert!(!super::meeting_has_title(&dir), "meta.json with no title");

        std::fs::write(&meta, r#"{"id":"x","title":"   "}"#).expect("write");
        assert!(!super::meeting_has_title(&dir), "whitespace is not a title");

        super::update_meeting_meta_title(&dir, "Migrazione tag NFC");
        assert!(super::meeting_has_title(&dir), "named now");

        let _ = std::fs::remove_dir_all(&dir);
    }

    use super::*;

    // ── Bounded join: stop() must NEVER hang on a wedged worker ──────
    // Regression guard for the macOS 26 CoreAudio HAL wedge that froze
    // the whole app on meeting stop (Francesco, 2026-07-06). We can't
    // reproduce the OS wedge in a unit test, but we CAN pin the invariant
    // that makes the app robust to it: the join returns promptly even
    // when the joined thread is stuck.

    #[test]
    fn join_bounded_times_out_promptly_on_a_wedged_thread() {
        let h = thread::spawn(|| {
            thread::sleep(Duration::from_secs(30));
            42
        });
        let start = Instant::now();
        let outcome = join_bounded(h, Duration::from_millis(100));
        assert!(matches!(outcome, BoundedJoin::TimedOut));
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "join_bounded must return on timeout, not wait out the wedged thread"
        );
    }

    #[test]
    fn join_bounded_returns_the_value_on_clean_exit() {
        let h = thread::spawn(|| 42);
        match join_bounded(h, Duration::from_secs(5)) {
            BoundedJoin::Done(v) => assert_eq!(v, 42),
            other => panic!("expected Done(42), got {other:?}"),
        }
    }

    #[test]
    fn join_bounded_reports_a_panicking_thread() {
        let h = thread::spawn(|| -> i32 { panic!("boom") });
        assert!(matches!(
            join_bounded(h, Duration::from_secs(5)),
            BoundedJoin::Panicked
        ));
    }

    // ── No-mic system-audio recording (mic-clock-driven worker fix) ──

    #[test]
    fn slice_or_zeros_exact_window_when_in_bounds() {
        let buf = [1.0_f32, 2.0, 3.0, 4.0];
        assert_eq!(slice_or_zeros(&buf, 1, 3), vec![2.0, 3.0]);
        assert_eq!(slice_or_zeros(&buf, 0, 4), vec![1.0, 2.0, 3.0, 4.0]);
    }

    #[test]
    fn slice_or_zeros_zero_fills_short_tail() {
        let buf = [1.0_f32, 2.0, 3.0];
        // Window extends past the buffer → real samples then zeros.
        assert_eq!(slice_or_zeros(&buf, 1, 5), vec![2.0, 3.0, 0.0, 0.0]);
    }

    #[test]
    fn slice_or_zeros_all_zeros_when_buffer_empty() {
        // The mic-less case: primary buffer is empty, the window must still
        // come back full-length (all silence) so the WAV writers stay in
        // lockstep with the system track.
        let empty: [f32; 0] = [];
        assert_eq!(slice_or_zeros(&empty, 0, 3), vec![0.0, 0.0, 0.0]);
        // Start beyond a non-empty buffer → all zeros too.
        let buf = [1.0_f32, 2.0];
        assert_eq!(slice_or_zeros(&buf, 5, 8), vec![0.0, 0.0, 0.0]);
    }

    #[test]
    fn slice_or_zeros_empty_window() {
        let buf = [1.0_f32, 2.0, 3.0];
        assert_eq!(slice_or_zeros(&buf, 2, 2), Vec::<f32>::new());
    }

    #[test]
    fn no_mic_detected_only_when_primary_empty_and_grace_met() {
        // Mic present (primary grew) → never switch to the secondary clock.
        assert!(!no_mic_detected(1, 1_000_000, 96_000));
        // Mic empty but not enough system audio yet → wait (mic may be late).
        assert!(!no_mic_detected(0, 95_999, 96_000));
        // Mic empty AND system has crossed the grace window → no mic.
        assert!(no_mic_detected(0, 96_000, 96_000));
        assert!(no_mic_detected(0, 200_000, 96_000));
    }

    #[test]
    fn mix_windows_soft_limits_peaks_without_hard_clip() {
        let mic = [0.5_f32, -0.5, 0.8, -0.8];
        let sys = [0.25_f32, -0.25, 0.8, -0.8];
        let out = mix_windows(&mic, &sys);
        // Below the knee (0.75): summed and passed through unchanged.
        assert!((out[0] - 0.75).abs() < 1e-6, "got {}", out[0]);
        assert!((out[1] + 0.75).abs() < 1e-6, "got {}", out[1]);
        // Above the knee (raw sum 1.6): soft-limited close to but strictly
        // below 1.0, NOT hard-clamped to exactly 1.0 (no clipping clicks).
        assert!(out[2] > 0.95 && out[2] < 1.0, "got {}", out[2]);
        assert!(out[3] < -0.95 && out[3] > -1.0, "got {}", out[3]);
    }

    #[test]
    fn mix_windows_no_mic_equals_system() {
        // The fix's core promise: with the mic track all-silence, the mix
        // IS the system audio (so a mic-less meeting records the call).
        let mic = [0.0_f32, 0.0, 0.0];
        let sys = [0.3_f32, -0.4, 0.5];
        assert_eq!(mix_windows(&mic, &sys), vec![0.3, -0.4, 0.5]);
    }

    #[test]
    fn no_mic_windows_stay_in_lockstep() {
        // End-to-end of the per-tick windowing for a mic-less machine:
        // empty primary, growing secondary. All three WAV windows must be
        // the SAME length (else the .wav files desync), mic = silence,
        // mix = system.
        let primary: [f32; 0] = [];
        let secondary = [0.1_f32, 0.2, 0.3, 0.4, 0.5];
        let (start, end) = (1usize, 4usize);
        let new_mic = slice_or_zeros(&primary, start, end);
        let new_system = slice_or_zeros(&secondary, start, end);
        let new_synth = mix_windows(&new_mic, &new_system);
        assert_eq!(new_mic.len(), end - start);
        assert_eq!(new_system.len(), end - start);
        assert_eq!(new_synth.len(), end - start);
        assert_eq!(new_mic, vec![0.0, 0.0, 0.0]);
        assert_eq!(new_system, vec![0.2, 0.3, 0.4]);
        assert_eq!(new_synth, vec![0.2, 0.3, 0.4]);
    }

    #[test]
    fn mic_present_windows_match_legacy_read() {
        // Regression guard: when a mic IS present (primary == secondary
        // length after align), the windows equal the pre-fix behaviour —
        // exact primary slice, exact secondary slice, clamped sum.
        let primary = [0.1_f32, 0.2, 0.3, 0.4];
        let secondary = [0.05_f32, 0.05, 0.05, 0.05];
        let (start, end) = (1usize, 4usize);
        let new_mic = slice_or_zeros(&primary, start, end);
        let new_system = slice_or_zeros(&secondary, start, end);
        let new_synth = mix_windows(&new_mic, &new_system);
        assert_eq!(new_mic, vec![0.2, 0.3, 0.4]);
        assert_eq!(new_system, vec![0.05, 0.05, 0.05]);
        let expected = [0.25_f32, 0.35, 0.45];
        assert_eq!(new_synth.len(), expected.len());
        for (got, want) in new_synth.iter().zip(expected.iter()) {
            assert!((got - want).abs() < 1e-6, "got {got} want {want}");
        }
    }

    #[test]
    fn uuid_v4_format() {
        let id = uuid_v4_simple();
        assert_eq!(id.len(), 36);
        let chars: Vec<char> = id.chars().collect();
        assert_eq!(chars[8], '-');
        assert_eq!(chars[13], '-');
        assert_eq!(chars[18], '-');
        assert_eq!(chars[23], '-');
        // version-4 nibble at position 14
        assert_eq!(chars[14], '4');
    }

    #[test]
    fn uuid_v4_unique() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..1000 {
            seen.insert(uuid_v4_simple());
        }
        assert_eq!(seen.len(), 1000);
    }

    #[test]
    fn finalize_meta_preserves_started_at() {
        // Reproduces the date-jump bug: the stop-time meta write used to
        // replace the file, dropping `started_at`; the UI then ordered by
        // file mtime, so editing a title reordered the meeting.
        let tmp = std::env::temp_dir().join(format!("dimmy_meta_{}", uuid_v4_simple()));
        std::fs::create_dir_all(&tmp).unwrap();
        let initial = serde_json::json!({
            "id": "abc",
            "started_at": 1234.5_f64,
            "device_sample_rate": 48000,
        });
        std::fs::write(
            tmp.join("meta.json"),
            serde_json::to_string(&initial).unwrap(),
        )
        .unwrap();

        finalize_meeting_meta(&tmp, "abc", 42.0, 7, serde_json::json!({ "status": "ok" }));

        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(tmp.join("meta.json")).unwrap()).unwrap();
        // Start-time fields survive the merge…
        assert_eq!(v["started_at"].as_f64(), Some(1234.5));
        assert_eq!(v["device_sample_rate"].as_i64(), Some(48000));
        // …and the end-of-meeting fields are written.
        assert_eq!(v["duration_secs"].as_f64(), Some(42.0));
        assert_eq!(v["chunk_count"].as_u64(), Some(7));
        assert!(v["ended_at"].as_f64().unwrap() > 0.0);

        // A subsequent title edit must not clobber started_at either.
        update_meeting_meta_title(&tmp, "My Meeting");
        let v2: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(tmp.join("meta.json")).unwrap()).unwrap();
        assert_eq!(v2["started_at"].as_f64(), Some(1234.5));
        assert_eq!(v2["title"].as_str(), Some("My Meeting"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    // ── TrackSink: meeting audio persistence (Ogg on Windows, WAV elsewhere) ──

    #[test]
    fn track_sink_preserves_every_sample() {
        // Regression guard for the recording path: a TrackSink must produce
        // a finalized, decodable file with every written sample preserved.
        // On non-Windows (incl. macOS, which records meetings as WAV) this
        // exercises the exact WAV branch the Mac meeting recorder relies on.
        let dir = std::env::temp_dir().join(format!("dimmy_tracksink_{}", uuid_v4_simple()));
        std::fs::create_dir_all(&dir).unwrap();

        let samples: Vec<f32> = (0..4800).map(|i| (i as f32 * 0.01).sin() * 0.5).collect();
        let mut sink = TrackSink::create(&dir, "audio_mic", 48_000).expect("sink create");
        sink.write(&samples);
        sink.flush();
        sink.finalize().expect("finalize must succeed on tempdir");

        if cfg!(any(target_os = "windows", target_os = "macos")) {
            let ogg = dir.join("audio_mic.ogg");
            assert!(ogg.exists(), "Windows/macOS must record .ogg");
            let bytes = std::fs::read(&ogg).unwrap();
            assert_eq!(&bytes[0..4], b"OggS", "valid Ogg stream magic");
        } else {
            let wav = dir.join("audio_mic.wav");
            assert!(
                wav.exists(),
                "Linux must record .wav (gate not widened yet)"
            );
            let reader = hound::WavReader::open(&wav).unwrap();
            let spec = reader.spec();
            assert_eq!(spec.sample_rate, 48_000);
            assert_eq!(spec.channels, 1);
            assert_eq!(spec.bits_per_sample, 16);
            let decoded = reader.into_samples::<i16>().count();
            assert_eq!(decoded, samples.len(), "every sample preserved");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn track_sink_clamps_out_of_range_and_ignores_empty() {
        // The WAV branch must clamp to [-1, 1] before int16 conversion
        // (CLAUDE.md audio invariant — un-clamped values would wrap to the
        // wrong sign as int16). An empty window must be a no-op, never a
        // panic. On Windows this just proves the encoder accepts the input
        // without panicking and still produces a valid Ogg.
        let dir = std::env::temp_dir().join(format!("dimmy_tracksink_clamp_{}", uuid_v4_simple()));
        std::fs::create_dir_all(&dir).unwrap();

        let mut sink = TrackSink::create(&dir, "audio", 16_000).expect("sink create");
        sink.write(&[]); // no-op, must not panic or write
        sink.write(&[2.0, -3.0, 0.5, -0.5]); // 2.0/-3.0 out of range
        sink.finalize().expect("finalize must succeed on tempdir");

        if cfg!(any(target_os = "windows", target_os = "macos")) {
            assert!(dir.join("audio.ogg").exists());
        } else {
            let wav = dir.join("audio.wav");
            let reader = hound::WavReader::open(&wav).unwrap();
            let decoded: Vec<i16> = reader.into_samples::<i16>().map(|s| s.unwrap()).collect();
            assert_eq!(decoded.len(), 4, "empty write skipped, 4 real samples kept");
            // 2.0 → clamp 1.0 → i16::MAX; -3.0 → clamp -1.0 → -i16::MAX.
            assert_eq!(decoded[0], i16::MAX);
            assert_eq!(decoded[1], -i16::MAX);
            // Clamp to [-1, 1] then *i16::MAX never reaches i16::MIN (-32768).
            for s in &decoded {
                assert!(*s >= -i16::MAX, "stays in clamped range");
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── AI Act art. 50(2) marking ────────────────────────────────────

    #[test]
    fn ai_marker_goes_after_a_leading_h1_so_title_sync_survives() {
        // Load-bearing: parse_recap_title aborts unless the FIRST non-empty
        // line is an H1. 30 of the 54 recaps in the real corpus have one.
        let recap = "# Autenticazione tag NFC

## Context

Testo.
";
        let out = mark_ai_generated(recap, None);
        let mut lines = out.lines();
        assert_eq!(lines.next(), Some("# Autenticazione tag NFC"));
        assert_eq!(lines.next(), Some(AI_GENERATED_TAG));
        assert_eq!(
            parse_recap_title(&out).as_deref(),
            Some("Autenticazione tag NFC"),
            "the marker must not cost the meeting its title"
        );
    }

    #[test]
    fn ai_marker_records_the_model_that_wrote_the_recap() {
        let recap = "# Titolo\n\n## Context\n\nTesto.\n";
        let out = mark_ai_generated(recap, Some("accounts/fireworks/models/kimi-k3"));
        assert!(
            out.contains("<!-- dimmy-ai-generated: true; by: Dimmy; model: accounts/fireworks/models/kimi-k3 -->"),
            "model must be recorded in the marker, got: {out}"
        );
        // The tag still sits on line 2 so parse_recap_title keeps working —
        // the longer marker must not disturb title sync.
        assert_eq!(parse_recap_title(&out).as_deref(), Some("Titolo"));
        // And an already-marked recap is left alone, model or not.
        assert_eq!(mark_ai_generated(&out, Some("claude-opus-5")), out);
    }

    #[test]
    fn ai_marker_falls_back_to_the_plain_tag_without_a_model() {
        // Every recap saved before the model parameter existed looks like
        // this, and a caller that does not know the writer must produce it
        // too rather than inventing an attribution.
        let recap = "# Titolo\n\nTesto.\n";
        assert!(mark_ai_generated(recap, None).contains(AI_GENERATED_TAG));
        assert!(mark_ai_generated(recap, Some("")).contains(AI_GENERATED_TAG));
        assert!(mark_ai_generated(recap, Some("<<>>")).contains(AI_GENERATED_TAG));
    }

    #[test]
    fn ai_marker_strips_the_picker_prefix_from_the_model() {
        // Hosts pass recap_model_override verbatim, and the picker encodes
        // the mode into it. The marker must name the model, not the mode.
        let recap = "# Titolo\n\nTesto.\n";
        assert!(mark_ai_generated(recap, Some("cloud:claude-opus-5"))
            .contains("model: claude-opus-5 -->"));
        assert!(
            mark_ai_generated(recap, Some("local:gemma-3-4b-it-q4.gguf"))
                .contains("model: gemma-3-4b-it-q4.gguf -->")
        );
    }

    #[test]
    fn ai_marker_model_cannot_break_out_of_the_html_comment() {
        // A model id carrying `-->` would close the comment early and spill
        // the rest into the rendered recap. Ids are ours today, but this
        // string ends up in a file the user reads and shares.
        let recap = "# Titolo\n\nTesto.\n";
        let out = mark_ai_generated(recap, Some("evil --> <script>alert(1)</script>"));
        assert!(!out.contains("<script>"), "must not emit markup: {out}");
        assert_eq!(
            out.matches("-->").count(),
            1,
            "exactly one comment terminator: {out}"
        );
        assert_eq!(out.matches("<!--").count(), 1, "exactly one comment opener");
    }

    #[test]
    fn ai_marker_preserves_crlf_line_endings() {
        // Regression: the old implementation rebuilt the document from
        // `lines()`, which strips the `\r` of a CRLF pair, losing a byte per
        // line. On a real recap that loss exceeded the inserted tag and blew
        // the no-content-lost postcondition — a process abort, because this
        // runs under a non-unwinding FFI frame. Kimi K3 via Fireworks answers
        // in CRLF; every provider tested before it used LF.
        for recap in [
            "# Titolo\r\n\r\n## Context\r\n\r\nTesto lungo abbastanza.\r\n",
            "## Context\r\n\r\nSenza titolo, tante righe.\r\nAltra riga.\r\n",
            "\r\n\r\n## Dopo righe vuote\r\n\r\nTesto.\r\n",
        ] {
            let out = mark_ai_generated(recap, None);
            assert!(
                out.len() > recap.len(),
                "marking must only ever add bytes, never drop them"
            );
            assert_eq!(
                out.matches(AI_GENERATED_TAG).count(),
                1,
                "exactly one marker"
            );
            // Every original byte survives: strip the inserted tag line back
            // out and the document must be identical to what came in.
            let restored = out.replacen(&format!("{AI_GENERATED_TAG}\n"), "", 1);
            assert_eq!(restored, recap, "CRLF document must round-trip verbatim");
            assert_eq!(
                mark_ai_generated(&out, None),
                out,
                "marking must stay idempotent on CRLF too"
            );
        }
    }

    #[test]
    fn ai_marker_goes_on_top_when_there_is_no_title() {
        // The LLM often opens with "## Context" or "## TL;DR" (24 of 54 real
        // recaps). parse_recap_title already returns None there, so a tag on
        // line 1 costs nothing.
        let recap = "## Context

Testo.
";
        let out = mark_ai_generated(recap, None);
        assert!(out.starts_with(AI_GENERATED_TAG));
        assert!(out.contains("## Context"));
        assert_eq!(parse_recap_title(recap), None);
    }

    #[test]
    fn ai_marker_is_idempotent() {
        // Regenerating a recap re-saves it; markers must not stack.
        let recap = "# Titolo

Testo.
";
        let once = mark_ai_generated(recap, None);
        let twice = mark_ai_generated(&once, None);
        assert_eq!(once, twice);
        assert_eq!(twice.matches("dimmy-ai-generated:").count(), 1);
    }

    #[test]
    fn ai_marker_never_drops_recap_content() {
        // This runs on the user's only copy of a meeting summary.
        for recap in [
            "# T

## Context

A

## Decisions

- uno
- due
",
            "## TL;DR

Riassunto
",
            "nessun heading affatto
",
            "# T
<!-- dimmy-type: technical -->

## Context
",
        ] {
            let out = mark_ai_generated(recap, None);
            for line in recap.lines() {
                assert!(
                    out.contains(line),
                    "line {line:?} lost when marking {recap:?}"
                );
            }
        }
    }

    #[test]
    fn ai_marker_leaves_an_empty_recap_alone() {
        assert_eq!(mark_ai_generated("", None), "");
        assert_eq!(mark_ai_generated("   \n", None), "   \n");
    }

    #[test]
    fn ai_marker_coexists_with_the_type_tag() {
        // Both tags live in the preamble; neither may displace the title.
        let recap = "# Titolo
<!-- dimmy-type: technical -->

## Context
";
        let out = mark_ai_generated(recap, None);
        assert_eq!(parse_recap_title(&out).as_deref(), Some("Titolo"));
        assert!(out.contains("dimmy-type: technical"));
        assert!(out.contains(AI_GENERATED_TAG));
    }

    #[test]
    fn ai_notice_is_localized_and_rejects_unknown_kinds() {
        // Mirrors consent::ui_text: the core owns the wording so all three
        // hosts render the same notice instead of half of it in English.
        assert_eq!(
            ai_notice_text("title", "en").as_deref(),
            Some("AI-generated summary")
        );
        assert_eq!(
            ai_notice_text("title", "it-IT").as_deref(),
            Some("Riassunto generato con AI"),
            "BCP-47 tags must collapse to the base language"
        );
        assert_eq!(
            ai_notice_text("hint", "it").as_deref(),
            Some("Rileggilo prima di condividerlo.")
        );
        // Unsupported language falls back to English, never to empty.
        assert_eq!(
            ai_notice_text("title", "ja").as_deref(),
            Some("AI-generated summary")
        );
        assert_eq!(ai_notice_text("nonesiste", "en"), None);
    }

    #[test]
    fn ai_notice_copy_follows_the_house_rules() {
        // UI copy in this codebase carries no em-dashes and no tildes: both
        // have broken things before (PowerShell 5.1 among them).
        for kind in ["title", "hint"] {
            for lang in ["en", "it", "es", "fr", "de", "pt"] {
                let s = ai_notice_text(kind, lang).expect("kind/lang must resolve");
                assert!(!s.is_empty(), "{kind}/{lang} must not be empty");
                assert!(
                    !s.contains('—') && !s.contains('~'),
                    "{kind}/{lang} breaks the UI copy rules: {s:?}"
                );
            }
        }
    }

    #[test]
    fn recap_for_sharing_swaps_the_invisible_marker_for_a_visible_one() {
        // Notion's markdown conversion eats HTML comments, so a page sent
        // there would carry NO marking at all. The visible notice replaces it.
        let recap = "# Titolo\n<!-- dimmy-ai-generated: true; by: Dimmy -->\n<!-- dimmy-type: technical -->\n\n## Context\n\nTesto.\n";
        let out = recap_for_sharing(recap, "it");
        assert!(
            !out.contains("dimmy-ai-generated") && !out.contains("dimmy-type"),
            "internal tags must not land in the shared page: {out:?}"
        );
        assert!(out.starts_with("> **Riassunto generato con AI**"));
        assert!(out.contains("Rileggilo prima di condividerlo."));
        // The recap itself survives intact.
        assert!(out.contains("# Titolo"));
        assert!(out.contains("## Context"));
        assert!(out.contains("Testo."));
    }

    #[test]
    fn recap_for_sharing_is_localized_and_never_returns_an_unmarked_body() {
        for lang in ["en", "it", "de", "ja"] {
            let out = recap_for_sharing("## Context\n\nTesto.\n", lang);
            let expected = ai_notice_text("title", lang).unwrap();
            assert!(
                out.contains(&expected),
                "{lang}: notice missing from shared recap"
            );
            assert!(out.contains("Testo."));
        }
        // Degenerate input still comes back marked rather than bare.
        let only_tags = "<!-- dimmy-ai-generated: true; by: Dimmy -->\n";
        let out = recap_for_sharing(only_tags, "en");
        assert!(out.contains("AI-generated summary"));
        assert!(!out.contains("dimmy-ai-generated"));
    }
}

#[cfg(test)]
mod transcript_time_order {
    use super::in_time_order;

    #[test]
    fn two_tracks_end_up_in_the_order_they_were_spoken() {
        let text = "[00:00:05] [mic] due\n[00:00:01] [Speaker 1] uno\n[00:00:08] [mic] tre\n";
        assert_eq!(
            in_time_order(text),
            "[00:00:01] [Speaker 1] uno\n[00:00:05] [mic] due\n[00:00:08] [mic] tre\n"
        );
    }

    #[test]
    fn lines_with_the_same_time_keep_their_order() {
        let text = "[00:00:01] [mic] a\n[00:00:01] [system] b\n";
        assert_eq!(in_time_order(text), text);
    }

    #[test]
    fn a_line_without_a_time_stays_with_the_one_before_it() {
        let text = "[00:00:05] [mic] due\nnota\n[00:00:01] [mic] uno\n";
        assert_eq!(
            in_time_order(text),
            "[00:00:01] [mic] uno\n[00:00:05] [mic] due\nnota\n"
        );
    }

    #[test]
    fn the_last_line_keeps_its_end_of_line() {
        assert_eq!(
            in_time_order("[00:00:02] [mic] b\n[00:00:01] [mic] a"),
            "[00:00:01] [mic] a\n[00:00:02] [mic] b\n"
        );
    }
}

#[cfg(test)]
mod meta_records {
    use super::*;

    struct TempDir(std::path::PathBuf);
    impl TempDir {
        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn tempdir() -> TempDir {
        let d = std::env::temp_dir().join(format!("dimmy-meta-rec-{}", uuid_v4_simple()));
        std::fs::create_dir_all(&d).unwrap();
        TempDir(d)
    }

    fn meta(dir: &std::path::Path) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(dir.join("meta.json")).unwrap()).unwrap()
    }

    #[test]
    fn an_import_has_the_shape_of_a_live_meeting() {
        let root = tempdir();
        let src = root.path().join("Voice memo.M4A");
        std::fs::write(&src, b"not really audio").unwrap();
        let dir = import_from_file(root.path(), Some(&src), "  ciao a tutti  ", 12.5).unwrap();
        let m = meta(&dir);
        assert_eq!(m["schema"], META_SCHEMA);
        assert_eq!(m["stage"], "stopped");
        assert_eq!(m["origin"], "file-load");
        assert_eq!(m["title"], "File: Voice memo");
        assert!(
            m["started_at"].is_f64(),
            "Unix seconds, like a live meeting: {m}"
        );
        assert_eq!(m["duration_secs"], 12.5);
        assert_eq!(m["transcript"]["status"], "ok");
        assert_eq!(m["id"], dir.file_name().unwrap().to_str().unwrap());
        assert_eq!(
            std::fs::read_to_string(dir.join("transcripts.txt")).unwrap(),
            "[00:00:00] [file] ciao a tutti\n"
        );
        assert!(dir.join("audio.m4a").is_file(), "keeps its own container");
    }

    #[test]
    fn an_import_without_a_file_still_has_a_title() {
        let root = tempdir();
        let dir = import_from_file(root.path(), None, "x", 0.0).unwrap();
        assert_eq!(meta(&dir)["title"], "File: Imported audio");
    }

    // A Telegram voice note is Opus. It used to be copied under the name
    // audio.wav, so the player opened Opus bytes as a WAV and played nothing.
    #[test]
    fn an_import_keeps_any_other_container_byte_for_byte_under_its_own_extension() {
        let root = tempdir();
        for name in ["note.opus", "voice.OGA", "clip.webm", "memo.m4a"] {
            let src = root.path().join(name);
            std::fs::write(&src, b"opus bytes, not a wav").unwrap();
            let dir = import_from_file(root.path(), Some(&src), "x", 1.0).unwrap();
            let ext = name.rsplit('.').next().unwrap().to_ascii_lowercase();
            let copy = dir.join(format!("audio.{ext}"));
            assert_eq!(
                std::fs::read(&copy).unwrap(),
                b"opus bytes, not a wav",
                "{name}"
            );
            assert!(!dir.join("audio.wav").exists(), "{name}");
            assert_eq!(
                crate::ffi::resolve_meeting_track(&dir, "audio").as_deref(),
                Some(copy.to_str().unwrap()),
                "the core finds {name} again"
            );
        }
    }

    // A WAV is ten times the Ogg the meeting sink writes: an import is
    // re-encoded, like a live meeting's audio.
    #[test]
    fn an_imported_wav_is_saved_as_ogg_with_the_same_length() {
        let root = tempdir();
        let src = root.path().join("call.wav");
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 44_100,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(&src, spec).unwrap();
        for i in 0..44_100 * 2 {
            let s = ((i as f32 * 0.05).sin() * 8000.0) as i16;
            w.write_sample(s).unwrap();
            w.write_sample(s).unwrap();
        }
        w.finalize().unwrap();
        let dir = import_from_file(root.path(), Some(&src), "x", 2.0).unwrap();
        // Linux meetings still record WAV (TrackSink::create), so there the
        // import is the same mono track as a WAV.
        let ogg_here = cfg!(any(target_os = "windows", target_os = "macos"));
        let ogg = dir.join(if ogg_here { "audio.ogg" } else { "audio.wav" });
        assert!(ogg.is_file(), "re-encoded with the meeting sink");
        if ogg_here {
            assert!(!dir.join("audio.wav").exists());
            let wav_len = std::fs::metadata(&src).unwrap().len();
            let ogg_len = std::fs::metadata(&ogg).unwrap().len();
            assert!(ogg_len * 4 < wav_len, "compressed: {ogg_len} vs {wav_len}");
        }
        let (samples, rate) = crate::ffi::decode_audio_any(ogg.to_str().unwrap()).unwrap();
        assert_eq!(rate, 44_100);
        let secs = samples.len() as f64 / rate as f64;
        assert!((secs - 2.0).abs() < 0.05, "mono, same length: {secs} s");
        assert!(samples.iter().all(|s| s.is_finite()));
    }

    #[test]
    fn a_wav_that_cannot_be_read_is_kept_as_it_is() {
        let root = tempdir();
        let src = root.path().join("broken.wav");
        std::fs::write(&src, b"RIFF but not really").unwrap();
        let dir = import_from_file(root.path(), Some(&src), "x", 1.0).unwrap();
        assert_eq!(
            std::fs::read(dir.join("audio.wav")).unwrap(),
            b"RIFF but not really"
        );
        assert!(!dir.join("audio.ogg").exists(), "no half-written Ogg left");
    }

    #[test]
    fn a_failed_recap_says_why_and_keeps_the_rest() {
        let dir = tempdir();
        update_meta(dir.path(), |o| {
            o.insert("started_at".into(), serde_json::json!(1.0));
        });
        record_recap(dir.path(), RecapOutcome::Pending, "");
        assert_eq!(meta(dir.path())["recap"]["status"], "pending");
        let long = "x".repeat(500);
        record_recap(dir.path(), RecapOutcome::Failed, &long);
        let m = meta(dir.path());
        assert_eq!(m["recap"]["status"], "failed");
        assert_eq!(m["recap"]["reason"].as_str().unwrap().len(), 200);
        assert_eq!(m["started_at"], 1.0);
    }

    #[test]
    fn a_saved_recap_replaces_a_failed_one() {
        let dir = tempdir();
        record_recap(dir.path(), RecapOutcome::Failed, "HTTP 401");
        save_post_process(dir.path(), "# Title\n\nBody", "", None, None).unwrap();
        assert_eq!(meta(dir.path())["recap"]["status"], "saved");
    }

    #[test]
    fn the_notion_page_and_a_regenerated_transcript_are_recorded() {
        let dir = tempdir();
        update_meta(dir.path(), |o| {
            o.insert("chunk_count".into(), serde_json::json!(0));
            o.insert(
                "transcript".into(),
                serde_json::json!({ "status": "failed", "reason": "network" }),
            );
        });
        record_notion_page(dir.path(), "abc", "https://www.notion.so/abc");
        record_retranscribed(dir.path(), 42, "parakeet");
        let m = meta(dir.path());
        assert_eq!(m["notion"]["page_id"], "abc");
        assert_eq!(m["chunk_count"], 42);
        assert_eq!(m["transcript"]["status"], "ok");
        assert_eq!(m["transcript"]["engine"], "parakeet");
        assert!(
            m["transcript"]["reason"].is_null(),
            "the old failure is gone: {m}"
        );
    }
}
