import Foundation

// MARK: - DimmyCore — Swift wrapper around the Rust FFI (ffi.rs)

/// Singleton that owns the Rust core lifecycle.
/// All methods are thread-safe (Rust uses Mutex internally).
/// What the Rust core could learn about the graphics device. Mirror of
/// `core/src/hardware.rs::GpuInfo` plus its verdict, and of the Windows
/// `Helpers/HardwareInfo.cs`.
///
/// `fitness` answers only whether the shipped models FIT, never how fast
/// they will be: the same 4 GB card ran whisper at 8 s and at 2 s per
/// window on one day, the difference being a stuck power limit. `line` is
/// nil when there is nothing honest to say, and the surfaces then render
/// nothing rather than a placeholder.
struct HardwareInfo: Sendable, Equatable {
    let name: String?
    let vramMB: Int64?
    let dedicated: Bool
    let appleSilicon: Bool
    let fitness: String
    let line: String?

    /// Which card the onboarding should arrive on. Exact mirror of the
    /// Windows `OnboardingPreselect.For` — one answer to one question, so
    /// the two platforms cannot drift into recommending opposite things.
    ///
    /// Only "poor" sends the user to the cloud. "unknown" means we could
    /// not read the GPU, which is not the same as knowing it is weak, and
    /// local needs no account and works offline. A nudge, never a lock:
    /// both cards stay tappable.
    var prefersCloud: Bool { fitness == "poor" }
}

final class DimmyCore {
    static let shared = DimmyCore()

    /// Standard buffer size for FFI string returns (64 KB).
    private static let bufferSize: Int32 = 65_536

    /// Large buffer for transcripts (512 KB).
    private static let transcriptBufferSize: Int32 = 524_288

    /// History rows (4 MB, same as Windows). The core truncates silently at
    /// the buffer size, and one long meeting row (transcript + word
    /// timestamps) is ~60 KB, so 200 rows in 64 KB parsed as nothing and
    /// the History page showed empty.
    private static let historyBufferSize: Int32 = 4 << 20

    /// Config snapshot (4 MB). It carries the prompts, the dictionary and
    /// the app rules, and a cut snapshot parses as nothing.
    private static let configBufferSize: Int32 = 4 << 20

    private init() {}

    /// True once `initialize()` has returned success. FFI calls panic
    /// in Rust if invoked before `dimmy_init()`; callers gate on this
    /// flag when the core may not yet be ready (e.g. permissions still
    /// pending so `initializeCoreAsync` hasn't fired).
    private(set) var isInitialized: Bool = false

    // MARK: - ONNX Runtime dylib path

    /// Resolve and export ORT_DYLIB_PATH BEFORE the first FFI call. The
    /// `ort` crate is built with the `load-dynamic` feature, so the
    /// Parakeet path opens libonnxruntime.dylib via this env var on
    /// first use. Lookup chain (first hit wins):
    ///   1. caller-provided env var (CI / dev)
    ///   2. Frameworks folder of the running .app (release / `Cmd+R`)
    ///   3. repo dev fallback core/target/onnxruntime-osx-arm64-<ver>/lib/
    /// If none resolve we leave the var unset; ort will surface a clear
    /// "library not loaded" only when Parakeet is actually invoked,
    /// keeping non-Parakeet flows unaffected.
    private static func configureOrtDylibPath() {
        if let existing = ProcessInfo.processInfo.environment["ORT_DYLIB_PATH"],
           !existing.isEmpty {
            return
        }
        let fm = FileManager.default
        let candidates: [String] = [
            Bundle.main.privateFrameworksPath.map { "\($0)/libonnxruntime.dylib" },
            Bundle.main.bundlePath.appending("/Contents/Frameworks/libonnxruntime.dylib"),
            devFallbackOrtPath(),
        ].compactMap { $0 }
        for path in candidates where fm.fileExists(atPath: path) {
            setenv("ORT_DYLIB_PATH", path, 1)
            print("[DimmyCore] ORT_DYLIB_PATH=\(path)")
            return
        }
        print("[DimmyCore] ORT_DYLIB_PATH unresolved (Parakeet path will fail until set)")
    }

    private static func devFallbackOrtPath() -> String? {
        // Walk up from the app bundle to the repo root and pick the
        // pinned arm64 dylib that scripts/download-onnxruntime.sh drops
        // under core/target/. Only used during `swift build` / Xcode
        // run-from-source; release .app installs hit the Frameworks
        // path above first.
        let bundlePath = Bundle.main.bundlePath
        let parts = bundlePath.split(separator: "/").map(String.init)
        guard parts.count >= 4 else { return nil }
        // Trim platforms/macos/build/.../Dimmy.app — repo root is 5+ levels up.
        // Conservative: try a few ancestor depths and pick the first hit.
        var candidate = (bundlePath as NSString).deletingLastPathComponent
        for _ in 0..<8 {
            let probe = "\(candidate)/core/target/onnxruntime-osx-arm64-1.22.0/lib/libonnxruntime.dylib"
            if FileManager.default.fileExists(atPath: probe) {
                return probe
            }
            candidate = (candidate as NSString).deletingLastPathComponent
            if candidate == "/" || candidate.isEmpty { break }
        }
        return nil
    }

    // MARK: - Lifecycle

    /// Initialize the Rust core. Call once at app launch.
    /// Returns true on success.
    @discardableResult
    func initialize() -> Bool {
        Self.configureOrtDylibPath()
        let result = dimmy_init()
        if result == 0 {
            isInitialized = true
            registerEventCallback()
            print("[DimmyCore] initialized successfully")
        } else {
            print("[DimmyCore] ERROR: init failed with code \(result)")
            Task { @MainActor in
                DictToastWindow.show(
                    kind: .error,
                    title: "Dimmy could not start",
                    body: "The engine failed to start (code \(result)). Quit and reopen Dimmy.")
            }
        }
        return result == 0
    }

    /// Shut down the Rust core. Call on app termination.
    func shutdown() {
        dimmy_shutdown()
        print("[DimmyCore] shutdown")
    }

    // MARK: - Event Callback

    private func registerEventCallback() {
        dimmy_set_event_callback(dimmyEventHandler)
    }

    // MARK: - Recording

    /// Start recording. Returns 0=OK, -1=no API key, -2=already recording.
    func startRecording() -> Int32 {
        let result = dimmy_start_recording()
        print("[DimmyCore] startRecording → \(result)")
        return result
    }

    /// Outcome of a stop-recording call. Mirrors Win's `TranscriptionResult`
    /// (`IsSkipped` / `IsEmpty` / text): the core's concurrency guard returns
    /// rc -9 when another stop is already running (mashed toggle, or toggle
    /// hotkey + pill Stop), and that case MUST be a no-op in the host — the
    /// winning call owns the transcript + its delivery.
    enum StopOutcome {
        /// Transcript text (may be empty for silent/empty audio).
        case transcript(String)
        /// rc -9 — a concurrent stop already owns this. Caller does NOTHING:
        /// no state reset, no paste. The winner drives the UI to idle.
        case skipped
        /// Any other negative rc — a genuine failure.
        case failed(Int32)
    }

    /// Stop recording and return the transcript. Blocking — call from a
    /// background thread.
    func stopRecording() -> StopOutcome {
        let bufLen = Self.transcriptBufferSize
        let buffer = UnsafeMutablePointer<CChar>.allocate(capacity: Int(bufLen))
        defer { buffer.deallocate() }
        buffer[0] = 0

        let written = dimmy_stop_recording(buffer, bufLen)
        if written == -9 {
            print("[DimmyCore] stopRecording: concurrent stop in progress (rc -9) — skipping")
            return .skipped
        }
        if written < 0 {
            print("[DimmyCore] ERROR: stopRecording failed with code \(written)")
            return .failed(written)
        }
        if written == 0 {
            return .transcript("")
        }
        return .transcript(String(cString: buffer))
    }

    /// Cancel recording without transcribing.
    func cancelRecording() {
        dimmy_cancel_recording()
        print("[DimmyCore] recording cancelled")
    }

    // MARK: - Config

    /// Get full config as parsed JSON dictionary.
    func getConfig() -> [String: Any]? {
        let bufLen = Self.configBufferSize
        let buffer = UnsafeMutablePointer<CChar>.allocate(capacity: Int(bufLen))
        defer { buffer.deallocate() }
        buffer[0] = 0

        let written = dimmy_get_config_json(buffer, bufLen)
        guard written > 0 else { return nil }

        let jsonStr = String(cString: buffer)
        guard let data = jsonStr.data(using: .utf8),
              let dict = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        else { return nil }

        return dict
    }

    /// Set config from a dictionary. Returns true on success.
    @discardableResult
    func setConfig(_ config: [String: Any]) -> Bool {
        // Hard guard: dimmy_set_config_json calls into state() which
        // panics with "dimmy_init() must be called before any other
        // function" when the Rust core hasn't finished initializing.
        // Without this guard, any UI interaction that happens during
        // the init window (~50 ms on this dev box, longer with cold
        // CoreML compile) hits the panic and SIGABRTs the whole app.
        // Hit live by scrolling the pill style dot in the first
        // moment after launch — backtrace landed unwrap_failed →
        // dimmy_set_config_json → DimmyCore.setConfig → cycleStyle.
        guard isInitialized else {
            print("[DimmyCore] setConfig dropped — core not yet initialized")
            return false
        }
        guard let data = try? JSONSerialization.data(withJSONObject: config),
              let jsonStr = String(data: data, encoding: .utf8)
        else { return false }

        return jsonStr.withCString { ptr in
            dimmy_set_config_json(ptr) == 0
        }
    }

    // MARK: - Audio

    /// Get current microphone amplitude (0.0 - 1.0).
    func getAmplitude() -> Float {
        dimmy_get_amplitude()
    }

    /// Peak amplitude of the secondary (system / loopback) audio buffer.
    /// 0.0 when no Mix-mode meeting is in flight. The Mac meeting window
    /// pairs this with `getAmplitude()` to draw a dual-band waveform.
    func getLoopbackAmplitude() -> Float {
        dimmy_get_loopback_amplitude()
    }

    /// Get list of audio input device names.
    func listDevices() -> [String] {
        let bufLen = Self.bufferSize
        let buffer = UnsafeMutablePointer<CChar>.allocate(capacity: Int(bufLen))
        defer { buffer.deallocate() }
        buffer[0] = 0

        let written = dimmy_list_devices_json(buffer, bufLen)
        guard written > 0 else { return [] }

        let jsonStr = String(cString: buffer)
        guard let data = jsonStr.data(using: .utf8),
              let arr = try? JSONSerialization.jsonObject(with: data) as? [String]
        else { return [] }

        return arr
    }

    /// Check audio device health. Returns diagnostic JSON.
    func checkAudioHealth() -> [String: Any]? {
        let bufLen = Self.bufferSize
        let buffer = UnsafeMutablePointer<CChar>.allocate(capacity: Int(bufLen))
        defer { buffer.deallocate() }
        buffer[0] = 0

        let written = dimmy_check_audio_health(buffer, bufLen)
        guard written > 0 else { return nil }

        let jsonStr = String(cString: buffer)
        guard let data = jsonStr.data(using: .utf8),
              let dict = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        else { return nil }

        return dict
    }

    // MARK: - LLM

    /// Cycle LLM style forward (+1) or backward (-1).
    func cycleLlmStyle(direction: Int32) {
        dimmy_cycle_llm_style(direction)
    }

    /// Cycle LLM tone forward (+1) or backward (-1).
    func cycleLlmTone(direction: Int32) {
        dimmy_cycle_llm_tone(direction)
    }

    /// Process text through LLM enhancement. Blocking — call from background thread.
    /// Returns enhanced text, or original text on failure.
    func processWithLLM(text: String) -> String {
        let bufLen = Self.transcriptBufferSize
        let buffer = UnsafeMutablePointer<CChar>.allocate(capacity: Int(bufLen))
        defer { buffer.deallocate() }
        buffer[0] = 0

        let written = text.withCString { textPtr in
            dimmy_process_with_llm(textPtr, buffer, bufLen)
        }

        if written < 0 {
            print("[DimmyCore] ERROR: processWithLLM failed")
            return text
        }
        if written == 0 {
            return text
        }
        return String(cString: buffer)
    }

    /// Command Mode transform. Given the user's selected text + the spoken
    /// instruction, returns the rewritten text on success, or nil + the rc
    /// on failure so the caller can surface the right message (-3 = no LLM
    /// key configured). Blocking — call from a background thread.
    func commandTransform(selection: String, spoken: String) -> (text: String?, rc: Int32) {
        let bufLen = Self.transcriptBufferSize
        let buffer = UnsafeMutablePointer<CChar>.allocate(capacity: Int(bufLen))
        defer { buffer.deallocate() }
        buffer[0] = 0

        let rc = selection.withCString { selPtr in
            spoken.withCString { spkPtr in
                dimmy_command_transform(selPtr, spkPtr, buffer, bufLen)
            }
        }
        if rc <= 0 {
            print("[DimmyCore] commandTransform rc=\(rc)")
            return (nil, rc)
        }
        return (String(cString: buffer), rc)
    }

    // MARK: - Hotkey grammar (cross-platform conflict detection)

    /// Returns `true` if two combos conflict per the Rust hotkey grammar
    /// — i.e. one keyset is a subset of the other so pressing the bigger
    /// one would also fire the smaller one. Used by the command hotkey
    /// recorder to reject a combo overlapping with the dictation or
    /// dictionary shortcut. Empty / unparseable strings never conflict
    /// (a disabled binding can't collide with anything).
    func hotkeyCombosConflict(_ a: String, _ b: String) -> Bool {
        a.withCString { ap in
            b.withCString { bp in
                dimmy_hotkey_combos_conflict(ap, bp) != 0
            }
        }
    }

    // MARK: - Dictation session

    /// What the core's session machine answers to an input.
    enum SessionAction: Int32 { case none = 0, start = 1, finish = 2, discard = 3, busy = 4 }

    enum SessionInput: Int32 { case press = 1, release = 2, stop = 3, startFailed = 4, delivered = 5, cancel = 6 }

    /// Feed the dictation session one input (core/src/dictation_session.rs).
    @discardableResult
    func dictationInput(_ input: SessionInput, command: Bool = false, hold: Bool = false) -> SessionAction {
        let rc = dimmy_dictation_input(input.rawValue, command ? 1 : 0, hold ? 1 : 0)
        precondition(rc >= 0, "dictation session refused input \(input)")
        return SessionAction(rawValue: rc) ?? .none
    }

    // MARK: - Shortcut recorder

    /// Open the core recorder for one shortcut. `current` = the four
    /// configured combos in the core grammar, for the conflict check.
    @discardableResult
    func recorderStart(target: String, current: [String: String]) -> Int32 {
        let data = (try? JSONSerialization.data(withJSONObject: current)) ?? Data("{}".utf8)
        let json = String(data: data, encoding: .utf8) ?? "{}"
        return target.withCString { t in
            json.withCString { j in dimmy_hotkey_recorder_start(t, j) }
        }
    }

    func recorderStop() {
        dimmy_hotkey_recorder_stop()
    }

    /// Feed one key; true = it belongs to the shortcut, consume it.
    func recorderKey(code: UInt16, down: Bool) -> Bool {
        dimmy_hotkey_recorder_key(UInt32(code), down ? 1 : 0) != 0
    }

    // MARK: - Stats

    /// Update cumulative stats.
    @discardableResult
    func updateStats(words: Int32, speakingSecs: Double) -> Bool {
        dimmy_update_stats(words, speakingSecs) == 0
    }

    // MARK: - Telemetry

    /// Whether PostHog analytics emission is currently enabled.
    var telemetryEnabled: Bool {
        get { dimmy_telemetry_is_enabled() == 1 }
        set { _ = dimmy_telemetry_set_enabled(newValue ? 1 : 0) }
    }

    /// Whether Sentry crash reporting is currently enabled.
    var crashReportingEnabled: Bool {
        get { dimmy_telemetry_is_crash_enabled() == 1 }
        set { _ = dimmy_telemetry_set_crash_enabled(newValue ? 1 : 0) }
    }

    /// Anonymous distinct_id (UUID) reported to PostHog. Empty if telemetry off.
    var telemetryAnonymousId: String {
        let bufLen = Self.bufferSize
        let buffer = UnsafeMutablePointer<CChar>.allocate(capacity: Int(bufLen))
        defer { buffer.deallocate() }
        buffer[0] = 0
        let written = dimmy_telemetry_anonymous_id(buffer, bufLen)
        guard written > 0 else { return "" }
        return String(cString: buffer)
    }

    /// Wipe + regenerate the anonymous_id (the "Reset analytics ID" button).
    func resetTelemetryAnonymousId() {
        _ = dimmy_telemetry_reset_anonymous_id()
    }

    /// Full telemetry status as a parsed JSON dict.
    func telemetryStatus() -> [String: Any]? {
        let bufLen = Self.bufferSize
        let buffer = UnsafeMutablePointer<CChar>.allocate(capacity: Int(bufLen))
        defer { buffer.deallocate() }
        buffer[0] = 0
        let written = dimmy_telemetry_status(buffer, bufLen)
        guard written > 0 else { return nil }
        let jsonStr = String(cString: buffer)
        guard let data = jsonStr.data(using: .utf8),
              let dict = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        else { return nil }
        return dict
    }

    /// Send a user feedback message through the Rust telemetry pipeline.
    /// Returns the raw FFI status so the UI can be truthful (no blanket
    /// "Sent!"): `1` enqueued · `0` empty · `-1` bad input · `-2`
    /// telemetry disabled (offer Enable & send) · `-3` no DSN compiled
    /// in (dev build — not available).
    @discardableResult
    func captureFeedback(kind: String, message: String, email: String?) -> Int32 {
        guard !message.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            return 0  // empty feedback = no-op
        }
        return kind.withCString { kindPtr in
            message.withCString { msgPtr in
                if let email, !email.isEmpty {
                    return email.withCString { emailPtr in
                        dimmy_telemetry_capture_feedback(kindPtr, msgPtr, emailPtr)
                    }
                }
                return dimmy_telemetry_capture_feedback(kindPtr, msgPtr, nil)
            }
        }
    }

    // MARK: - Autostart

    /// Whether Dimmy is registered to launch at login (auto-launch).
    var autostartEnabled: Bool {
        get { dimmy_autostart_is_enabled() == 1 }
        set { _ = dimmy_autostart_set_enabled(newValue ? 1 : 0) }
    }

    // MARK: - Diagnostics (audio probe lives at line 144 above)

    /// Build version reported by the Rust core (CARGO_PKG_VERSION).
    var coreVersion: String {
        let bufLen: Int32 = 64
        let buffer = UnsafeMutablePointer<CChar>.allocate(capacity: Int(bufLen))
        defer { buffer.deallocate() }
        buffer[0] = 0
        let written = dimmy_get_version(buffer, bufLen)
        guard written > 0 else { return "" }
        return String(cString: buffer)
    }

    /// Build flavor — "" (prod) or "staging". Drives the staging banner +
    /// title suffix in the SwiftUI views so a side-by-side tester can't
    /// confuse one flavor for the other. Mirrors Win BuildInfo.Flavor.
    var buildFlavor: String {
        let bufLen: Int32 = 64
        let buffer = UnsafeMutablePointer<CChar>.allocate(capacity: Int(bufLen))
        defer { buffer.deallocate() }
        buffer[0] = 0
        let written = dimmy_build_flavor(buffer, bufLen)
        guard written > 0 else { return "" }
        return String(cString: buffer)
    }

    /// True when this binary was built with `DIMMY_BUILD_FLAVOR=staging`.
    var isStagingBuild: Bool { buildFlavor == "staging" }

    /// Folder under Application Support that holds config.json,
    /// history.db, license.json, meetings/, dimmy.log. Reads the Rust
    /// core's compile-time `config_dir_name()` (DIMMY_CONFIG_NAMESPACE,
    /// default "dimmy") via FFI — NEVER derive it from the build flavor.
    ///
    /// Flavor and config-dir are decoupled (2026-05-16): a flavor=staging
    /// build that ships under the prod packId keeps the prod `dimmy` dir,
    /// while only the side-by-side tester build sets `dimmy-staging`.
    /// Deriving from `isStagingBuild` made the app read/write under
    /// `dimmy-staging` while the core wrote under `dimmy` — meetings
    /// "vanished" and the bundled MCP looked in the wrong dir. Always use
    /// this helper from Swift, never `appendingPathComponent("dimmy")`.
    var configDirName: String {
        let bufLen: Int32 = 128
        let buffer = UnsafeMutablePointer<CChar>.allocate(capacity: Int(bufLen))
        defer { buffer.deallocate() }
        buffer[0] = 0
        let written = dimmy_config_dir_name(buffer, bufLen)
        guard written > 0 else { return "dimmy" }
        let name = String(cString: buffer)
        return name.isEmpty ? "dimmy" : name
    }

    /// Full URL of the config directory under Application Support.
    /// Convenience wrapper; nil only on bizarre systems where the
    /// Application Support directory itself cannot be located.
    var configDirURL: URL? {
        FileManager.default.urls(
            for: .applicationSupportDirectory,
            in: .userDomainMask
        ).first?.appendingPathComponent(configDirName, isDirectory: true)
    }

    /// Effective meetings directory, honouring the user's
    /// `meeting_storage_path` override (the Rust core applies the
    /// writability fallback to the default `<configdir>/meetings`).
    /// Resolved FRESH on each access — the user can change it at runtime,
    /// so callers MUST NOT cache it. Mirrors Win `BuildInfo.MeetingsDirPath`.
    var meetingsDirURL: URL? {
        let bufLen: Int32 = 1024
        let buffer = UnsafeMutablePointer<CChar>.allocate(capacity: Int(bufLen))
        defer { buffer.deallocate() }
        buffer[0] = 0
        let written = dimmy_meetings_dir(buffer, bufLen)
        guard written > 0 else { return nil }
        let path = String(cString: buffer)
        return path.isEmpty ? nil : URL(fileURLWithPath: path, isDirectory: true)
    }

    // ── Claude Code subscription login ───────────────────────────
    //
    // Use the user's Anthropic Pro/Team/Max plan via the local
    // `claude` CLI instead of API-key credit. See
    // core/src/claude_code.rs for the design.

    enum ClaudeCodeStatus: Int32 {
        case ready = 0
        case notLoggedIn = 1
        case notInstalled = 2
    }

    /// Probe local Claude Code state. Cheap — no subprocess.
    var claudeCodeStatus: ClaudeCodeStatus {
        let raw = dimmy_claude_code_status()
        return ClaudeCodeStatus(rawValue: raw) ?? .notInstalled
    }

    /// Resolved path of the `claude` binary, or nil if not installed.
    var claudeCodeBinaryPath: String? {
        let bufLen: Int32 = 4096
        let buffer = UnsafeMutablePointer<CChar>.allocate(capacity: Int(bufLen))
        defer { buffer.deallocate() }
        buffer[0] = 0
        let written = dimmy_claude_code_binary_path(buffer, bufLen)
        guard written > 0 else { return nil }
        return String(cString: buffer)
    }

    /// Spawn `claude /login` in a new Terminal window (via
    /// osascript). Returns true on success. Caller polls
    /// `claudeCodeStatus` to detect login completion.
    @discardableResult
    func spawnClaudeCodeLogin() -> Bool {
        return dimmy_claude_code_spawn_login() == 0
    }

    /// Outcome of the Test Connection ping. Mirrors the Win
    /// `ClaudeCodePingResult` enum and the Rust FFI return-code table.
    enum ClaudeCodePingResult {
        case ok(elapsedMs: Int32)
        case notInstalled
        case notLoggedIn
        case spawnFailed
        case timeout
        case nonZeroExit
        case invalidUtf8
        case unknownError
    }

    /// Run a content-free "ping" prompt through the local CLI.
    /// BLOCKING — call from a background queue.
    func pingClaudeCode() -> ClaudeCodePingResult {
        let rc = dimmy_claude_code_ping()
        if rc > 0 { return .ok(elapsedMs: rc) }
        switch rc {
        case -1: return .notInstalled
        case -2: return .notLoggedIn
        case -3: return .spawnFailed
        case -4: return .timeout
        case -5: return .nonZeroExit
        case -6: return .invalidUtf8
        default: return .unknownError
        }
    }

    // ── Setup wizard support (Node.js detection + cache recheck) ──

    /// Node.js detection snapshot for the setup wizard's Step 1.
    /// Mirror of the Rust JSON envelope.
    struct NodeStatus {
        let found: Bool
        let path: String?
        let version: String?
        let major: Int?
        let meetsMinimum: Bool

        static let missing = NodeStatus(
            found: false, path: nil, version: nil,
            major: nil, meetsMinimum: false)
    }

    /// Probe for a local Node.js install. Returns a structured snapshot
    /// the setup wizard binds to. `meetsMinimum` is true iff
    /// `major >= 18` (claude-code's minimum runtime).
    func nodeStatus() -> NodeStatus {
        let bufLen: Int32 = 2048
        let buffer = UnsafeMutablePointer<CChar>.allocate(capacity: Int(bufLen))
        defer { buffer.deallocate() }
        buffer[0] = 0
        let written = dimmy_claude_code_node_status(buffer, bufLen)
        guard written > 0,
              let data = String(cString: buffer).data(using: .utf8),
              let raw = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            return .missing
        }
        let found = raw["found"] as? Bool ?? false
        if !found { return .missing }
        return NodeStatus(
            found: true,
            path: raw["path"] as? String,
            version: raw["version"] as? String,
            major: raw["major"] as? Int,
            meetsMinimum: raw["meets_minimum"] as? Bool ?? false)
    }

    /// Invalidate cached binary lookups (claude + node) and return
    /// the fresh Claude Code status. Used by the wizard's "I installed
    /// it, recheck" buttons — without this, Dimmy keeps stale "not
    /// found" answers until restart.
    @discardableResult
    func recheckClaudeCode() -> ClaudeCodeStatus {
        let raw = dimmy_claude_code_recheck()
        return ClaudeCodeStatus(rawValue: raw) ?? .notInstalled
    }

    // MARK: - Codex (OpenAI / ChatGPT subscription) CLI
    // Mirror of the Claude Code methods above, reusing the same
    // ClaudeCodeStatus + ClaudeCodePingResult enums (identical contracts).

    var codexStatus: ClaudeCodeStatus {
        ClaudeCodeStatus(rawValue: dimmy_codex_status()) ?? .notInstalled
    }

    var codexBinaryPath: String? {
        let bufLen: Int32 = 4096
        let buffer = UnsafeMutablePointer<CChar>.allocate(capacity: Int(bufLen))
        defer { buffer.deallocate() }
        buffer[0] = 0
        let written = dimmy_codex_binary_path(buffer, bufLen)
        guard written > 0 else { return nil }
        return String(cString: buffer)
    }

    @discardableResult
    func spawnCodexLogin() -> Bool {
        return dimmy_codex_spawn_login() == 0
    }

    /// Content-free "ping" through `codex exec`. BLOCKING — call from a
    /// background queue.
    func pingCodex() -> ClaudeCodePingResult {
        let rc = dimmy_codex_ping()
        if rc > 0 { return .ok(elapsedMs: rc) }
        switch rc {
        case -1: return .notInstalled
        case -2: return .notLoggedIn
        case -3: return .spawnFailed
        case -4: return .timeout
        case -5: return .nonZeroExit
        case -6: return .invalidUtf8
        default: return .unknownError
        }
    }

    @discardableResult
    func recheckCodex() -> ClaudeCodeStatus {
        ClaudeCodeStatus(rawValue: dimmy_codex_recheck()) ?? .notInstalled
    }

    // MARK: - Claude Desktop MCP bridge

    /// One-shot snapshot of the MCP bridge state. Mirror of the Rust
    /// `dimmy_claude_desktop_status` JSON envelope. Every field is
    /// optional — "present" means "fact known", "absent" means the
    /// host should render a neutral / probing state. `configPatched`
    /// is a legacy alias of `extensionInstalled` kept for code paths
    /// that haven't migrated yet; new code reads extensionInstalled.
    struct ClaudeDesktopStatus {
        let installed: Bool
        let installPath: String?
        let extensionPath: String?
        let extensionInstalled: Bool
        let extensionEnabled: Bool
        let extensionVersion: String?
        let entryCommand: String?
        let heartbeatAgeSecs: Int64?
        let lastCallTool: String?
        let lastCallAgoSecs: Int64?
        let lastCallOk: Bool?
        let lastCallElapsedMs: Int64?

        var configPatched: Bool { extensionInstalled }

        static let empty = ClaudeDesktopStatus(
            installed: false, installPath: nil, extensionPath: nil,
            extensionInstalled: false, extensionEnabled: false,
            extensionVersion: nil, entryCommand: nil,
            heartbeatAgeSecs: nil, lastCallTool: nil,
            lastCallAgoSecs: nil, lastCallOk: nil, lastCallElapsedMs: nil)
    }

    func claudeDesktopStatus() -> ClaudeDesktopStatus {
        let bufSize = 2048
        var buf = [CChar](repeating: 0, count: bufSize)
        let n = dimmy_claude_desktop_status(&buf, Int32(bufSize))
        guard n > 0 else { return .empty }
        let json = String(cString: buf)
        guard let data = json.data(using: .utf8),
              let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        else { return .empty }

        let installed = obj["installed"] as? Bool ?? false
        let installPath = obj["install_path"] as? String
        let extPath = obj["extension_path"] as? String
        let extInstalled = obj["extension_installed"] as? Bool ?? false
        let extEnabled = obj["extension_enabled"] as? Bool ?? false
        let extVersion = obj["extension_version"] as? String
        let entryCmd = obj["entry_command"] as? String
        let hbAge = (obj["heartbeat_age_secs"] as? NSNumber)?.int64Value

        var lcTool: String? = nil
        var lcAgo: Int64? = nil
        var lcOk: Bool? = nil
        var lcMs: Int64? = nil
        if let lc = obj["last_call"] as? [String: Any] {
            lcTool = lc["tool"] as? String
            lcAgo = (lc["ago_secs"] as? NSNumber)?.int64Value
            lcOk = lc["ok"] as? Bool
            lcMs = (lc["elapsed_ms"] as? NSNumber)?.int64Value
        }

        return ClaudeDesktopStatus(
            installed: installed, installPath: installPath,
            extensionPath: extPath, extensionInstalled: extInstalled,
            extensionEnabled: extEnabled, extensionVersion: extVersion,
            entryCommand: entryCmd, heartbeatAgeSecs: hbAge,
            lastCallTool: lcTool, lastCallAgoSecs: lcAgo,
            lastCallOk: lcOk, lastCallElapsedMs: lcMs)
    }

    /// Install Dimmy as a Claude Desktop extension. Copies the
    /// dimmy-mcp binary into the user's Claude Extensions dir, drops
    /// a manifest.json + icon.png next to it, flips the per-extension
    /// enable flag. Idempotent. Returns true on success.
    func installClaudeDesktopExtension(binaryPath: String, version: String) -> Bool {
        return binaryPath.withCString { binPtr in
            version.withCString { verPtr in
                dimmy_claude_desktop_install(binPtr, verPtr) == 0
            }
        }
    }

    /// Remove the Dimmy Claude Desktop extension dir + its settings
    /// file. Returns true iff something was actually removed.
    /// Bring an already-installed Claude Desktop extension up to this
    /// version. True only when it actually replaced something.
    ///
    /// The extension is a COPY of dimmy-mcp inside Claude Desktop own
    /// folder, written once by the connect wizard, so without this an
    /// update left Claude spawning the previous binary for ever.
    /// Installs nothing for a user who never connected.
    func refreshClaudeDesktopExtension(binaryPath: String, version: String) -> Bool {
        return binaryPath.withCString { binPtr in
            version.withCString { verPtr in
                dimmy_claude_desktop_refresh(binPtr, verPtr) == 1
            }
        }
    }

    func uninstallClaudeDesktopExtension() -> Bool {
        return dimmy_claude_desktop_uninstall() == 1
    }

    /// Emit a typed telemetry event. `props` is a Swift dict that
    /// will be JSON-encoded and passed to the Rust dispatcher.
    /// Non-categorical or unknown event names silently drop (-2).
    func trackEvent(_ name: String, _ props: [String: Any] = [:]) {
        let propsJson: String
        if props.isEmpty {
            propsJson = ""
        } else if let data = try? JSONSerialization.data(withJSONObject: props),
                  let json = String(data: data, encoding: .utf8) {
            propsJson = json
        } else {
            return
        }
        name.withCString { namePtr in
            if propsJson.isEmpty {
                _ = dimmy_telemetry_track_typed(namePtr, nil)
            } else {
                propsJson.withCString { propsPtr in
                    _ = dimmy_telemetry_track_typed(namePtr, propsPtr)
                }
            }
        }
    }

    /// GPU known-bad status as parsed JSON. `enabled` indicates whether
    /// the marker is currently set (forcing CPU fallback).
    func gpuStatus() -> [String: Any]? {
        let bufLen: Int32 = 4096
        let buffer = UnsafeMutablePointer<CChar>.allocate(capacity: Int(bufLen))
        defer { buffer.deallocate() }
        buffer[0] = 0
        let written = dimmy_gpu_get_status(buffer, bufLen)
        guard written > 0 else { return nil }
        let jsonStr = String(cString: buffer)
        guard let data = jsonStr.data(using: .utf8),
              let dict = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        else { return nil }
        return dict
    }

    /// Best-effort description of the graphics device, for the onboarding
    /// local-vs-cloud choice and the Diagnostics pane. Mirror of Win
    /// `HardwareInfo.Parse(DimmyNative.HardwareJson())`.
    ///
    /// `fitness` answers only whether the shipped models FIT, never how
    /// fast they will be — see core/src/hardware.rs for why that
    /// distinction is load-bearing. Returns nil when there is nothing
    /// honest to report, and callers then show nothing.
    func hardwareInfo() -> HardwareInfo? {
        let bufLen: Int32 = 4096
        let buffer = UnsafeMutablePointer<CChar>.allocate(capacity: Int(bufLen))
        defer { buffer.deallocate() }
        buffer[0] = 0
        let written = dimmy_hardware_json(buffer, bufLen)
        guard written > 0 else { return nil }
        let jsonStr = String(cString: buffer)
        guard let data = jsonStr.data(using: .utf8),
              let dict = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        else { return nil }
        return HardwareInfo(
            name: dict["name"] as? String,
            vramMB: (dict["vram_mb"] as? NSNumber)?.int64Value,
            dedicated: dict["dedicated"] as? Bool ?? false,
            appleSilicon: dict["apple_silicon"] as? Bool ?? false,
            fitness: dict["fitness"] as? String ?? "unknown",
            line: dict["line"] as? String
        )
    }

    /// Clear the GPU known-bad marker so Metal is re-probed next launch.
    func gpuClearKnownBad() {
        _ = dimmy_gpu_clear_known_bad()
    }

    // MARK: - Utility

    /// Check if an API key is configured.
    var hasApiKey: Bool {
        dimmy_has_api_key() == 1
    }

    /// Check if recording is active.
    var isRecording: Bool {
        dimmy_is_recording() == 1
    }

    // MARK: - Local STT Models

    /// Get available local models with download status. Returns JSON array of dicts.
    func listLocalModels() -> [[String: Any]]? {
        let bufLen = Self.bufferSize
        let buffer = UnsafeMutablePointer<CChar>.allocate(capacity: Int(bufLen))
        defer { buffer.deallocate() }
        buffer[0] = 0

        let written = dimmy_list_local_models(buffer, bufLen)
        guard written > 0 else { return nil }

        let jsonStr = String(cString: buffer)
        guard let data = jsonStr.data(using: .utf8),
              let arr = try? JSONSerialization.jsonObject(with: data) as? [[String: Any]]
        else { return nil }

        return arr
    }

    /// Download a model file. BLOCKING — call from a background thread.
    /// Returns true on success.
    func downloadModel(_ filename: String) -> Bool {
        let result = filename.withCString { ptr in
            dimmy_download_model(ptr)
        }
        if result != 0 {
            print("[DimmyCore] ERROR: downloadModel(\(filename)) failed with code \(result)")
        }
        return result == 0
    }

    /// Check if a model file exists locally.
    func modelExists(_ filename: String) -> Bool {
        filename.withCString { ptr in
            dimmy_model_exists(ptr) == 1
        }
    }

    /// Where whisper's Core ML encoder stands for `filename`: `available`
    /// = upstream publishes one for this architecture AND this build can use
    /// it; `present` = unpacked next to the model, so the encoder runs on the
    /// Neural Engine instead of the GPU the window server draws with.
    /// `prepared` = macOS has compiled it for this machine; until then whisper
    /// keeps the GPU encoder, and `preparing` says the compile is running.
    func coremlEncoderStatus(_ filename: String)
        -> (available: Bool, present: Bool, prepared: Bool, preparing: Bool, bundle: String) {
        let bufLen = Self.bufferSize
        let buffer = UnsafeMutablePointer<CChar>.allocate(capacity: Int(bufLen))
        defer { buffer.deallocate() }
        buffer[0] = 0
        let written = filename.withCString { dimmy_coreml_encoder_status($0, buffer, bufLen) }
        guard written > 0,
              let data = String(cString: buffer).data(using: .utf8),
              let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        else { return (false, false, false, false, "") }
        let supported = obj["supported"] as? Bool ?? false
        return (supported && (obj["available"] as? Bool ?? false),
                supported && (obj["present"] as? Bool ?? false),
                supported && (obj["prepared"] as? Bool ?? false),
                supported && (obj["preparing"] as? Bool ?? false),
                obj["bundle"] as? String ?? "")
    }

    /// Start compiling an already-downloaded Core ML encoder for this Mac.
    /// Returns true when a preparation is running as a result. Not blocking:
    /// the compile runs on a core thread and reports through `coreml_prepare`.
    /// Needed because preparation otherwise only starts at launch, on a model
    /// change, or right after the bundle download — leaving a downloaded but
    /// uncompiled bundle with no way to get going.
    func coremlPrepare(_ filename: String) -> Bool {
        filename.withCString { dimmy_coreml_prepare($0) == 1 }
    }

    /// Download + unpack the Core ML encoder. BLOCKING, call from a
    /// background thread. Progress arrives as `model_download_progress`
    /// carrying the whisper model's filename, same as the .bin download.
    func downloadCoremlEncoder(_ filename: String) -> Bool {
        let result = filename.withCString { dimmy_coreml_encoder_download($0) }
        if result != 0 {
            print("[DimmyCore] ERROR: downloadCoremlEncoder(\(filename)) failed with code \(result)")
        }
        return result == 0
    }

    /// Directory of the meeting currently recording, or nil.
    ///
    /// Authoritative, unlike picking the newest directory by mtime: any
    /// file written inside a PAST meeting (a transcript load, a notes
    /// save) makes that one look freshest and masks the live one.
    func meetingActiveDir() -> String? {
        let bufLen = Self.bufferSize
        let buffer = UnsafeMutablePointer<CChar>.allocate(capacity: Int(bufLen))
        defer { buffer.deallocate() }
        buffer[0] = 0
        let written = dimmy_meeting_active_dir(buffer, bufLen)
        guard written > 0 else { return nil }
        let s = String(cString: buffer)
        return s.isEmpty ? nil : s
    }

    // MARK: - Qwen3-ASR (third local STT backend)

    /// The catalog, with per-entry download status. One entry is TWO
    /// files, so `downloaded` means both halves are on disk.
    func listQwenAsrModels() -> [[String: Any]]? {
        let bufLen = Self.bufferSize
        let buffer = UnsafeMutablePointer<CChar>.allocate(capacity: Int(bufLen))
        defer { buffer.deallocate() }
        buffer[0] = 0

        let written = dimmy_qwen_asr_models_json(buffer, bufLen)
        guard written > 0 else { return nil }

        let jsonStr = String(cString: buffer)
        guard let data = jsonStr.data(using: .utf8),
              let arr = try? JSONSerialization.jsonObject(with: data) as? [[String: Any]]
        else { return nil }

        return arr
    }

    /// True only when BOTH halves of the named variant are on disk.
    func qwenAsrBundlePresent(_ modelFile: String) -> Bool {
        dimmy_qwen_asr_bundle_present(modelFile) == 1
    }

    /// Fetch both halves. BLOCKING -- call from a background thread.
    /// Progress arrives as "qwen_asr_download_progress" events.
    @discardableResult
    func downloadQwenAsr(_ modelFile: String) -> Bool {
        let result = dimmy_qwen_asr_download(modelFile)
        if result != 0 {
            print("[DimmyCore] ERROR: downloadQwenAsr failed with code \(result)")
        }
        return result == 0
    }

    // MARK: - Download center

    /// 0 queued, 1 already queued/downloading, -1 unknown id. Non-blocking.
    @discardableResult
    func enqueueModelDownload(_ id: String) -> Int32 {
        dimmy_model_download_enqueue(id)
    }

    @discardableResult
    func cancelModelDownload(_ id: String) -> Int32 {
        dimmy_model_download_cancel(id)
    }

    /// BLOCKING — call off the main thread. 0 removed, 1 nothing on disk,
    /// 2 downloading, -1 unknown id, -2 in use, -3 not deletable here.
    func deleteModel(_ id: String) -> Int32 {
        dimmy_model_delete(id)
    }

    // MARK: - Whistle (CPU-only local STT backend)

    /// 1 = on disk, 0 = not downloaded, -1 = no engine for this Mac.
    func whistleStatus() -> Int {
        Int(dimmy_whistle_status())
    }

    func whistleSizeMb() -> Int {
        Int(dimmy_whistle_size_mb())
    }

    /// BLOCKING — call from a background thread. Progress arrives as
    /// "whistle_download_progress" events on the global handler.
    @discardableResult
    func downloadWhistle() -> Bool {
        let result = dimmy_whistle_download()
        if result != 0 {
            print("[DimmyCore] ERROR: downloadWhistle failed with code \(result)")
        }
        return result == 0
    }

    // MARK: - Nemotron (streaming local STT backend)

    /// 1 = on disk, 0 = not downloaded, -1 = not available on this Mac.
    func nemotronStatus() -> Int {
        Int(dimmy_nemotron_status())
    }

    func nemotronSizeMb() -> Int {
        Int(dimmy_nemotron_size_mb())
    }

    func nemotronFullStatus() -> Int {
        Int(dimmy_nemotron_full_status())
    }

    func nemotronFullSizeMb() -> Int {
        Int(dimmy_nemotron_full_size_mb())
    }

    func downloadNemotronFull() -> Bool {
        dimmy_nemotron_full_download() == 0
    }

    func nemotronRestartNeeded() -> Bool {
        dimmy_nemotron_restart_needed() == 1
    }

    /// BLOCKING — call from a background thread. Progress arrives as
    /// "nemotron_download_progress" events on the global handler.
    @discardableResult
    func downloadNemotron() -> Bool {
        let result = dimmy_nemotron_download()
        if result != 0 {
            print("[DimmyCore] ERROR: downloadNemotron failed with code \(result)")
        }
        return result == 0
    }

    // MARK: - Parakeet (alternative local STT backend)

    /// 1 = bundle complete on disk, 0 = missing or partial.
    func parakeetBundlePresent() -> Bool {
        dimmy_parakeet_bundle_present() == 1
    }

    /// Download the ~2.5 GB Parakeet bundle into the dimmy config dir.
    /// BLOCKING — call from a background thread. Progress arrives as
    /// "parakeet_bundle_download_progress" events on the global handler.
    @discardableResult
    func downloadParakeetBundle() -> Bool {
        let result = dimmy_parakeet_download_bundle()
        if result != 0 {
            print("[DimmyCore] ERROR: downloadParakeetBundle failed with code \(result)")
        }
        return result == 0
    }

    // MARK: - Speaker diarization

    /// 1 = both diarization graphs are on disk.
    func diarizationModelPresent() -> Bool {
        dimmy_diarization_model_present() == 1
    }

    /// Download the ~104 MB diarization model. BLOCKING — call from a
    /// background thread. Progress arrives as "diarization_download_progress".
    @discardableResult
    func downloadDiarizationModel() -> Bool {
        let result = dimmy_diarization_download()
        if result != 0 {
            print("[DimmyCore] ERROR: downloadDiarizationModel failed with code \(result)")
        }
        return result == 0
    }

    /// Rename speaker `id` of the meeting in `dir`. Returns the core rc:
    /// 0 ok, -4 invalid name, -5 duplicate, other negatives = failure.
    func meetingRenameSpeaker(dir: String, id: String, name: String) -> Int32 {
        dir.withCString { d in
            id.withCString { i in
                name.withCString { n in dimmy_meeting_rename_speaker(d, i, n) }
            }
        }
    }

    /// Pre-load the Parakeet sessions on a background thread so the
    /// user's first real recording doesn't pay the ~6 s cold path.
    /// No-op if the bundle isn't present yet — caller doesn't need
    /// to gate.
    @discardableResult
    func warmupParakeet() -> Bool {
        let result = dimmy_parakeet_warmup()
        if result != 0 {
            print("[DimmyCore] parakeet warmup skipped (rc=\(result))")
        }
        return result == 0
    }

    // MARK: - Local LLM Models

    /// List available local LLM models with download status.
    func listLLMModels() -> [[String: Any]]? {
        let bufLen = Self.bufferSize
        let buffer = UnsafeMutablePointer<CChar>.allocate(capacity: Int(bufLen))
        defer { buffer.deallocate() }
        buffer[0] = 0

        let written = dimmy_list_llm_models(buffer, bufLen)
        guard written > 0 else { return nil }

        let jsonStr = String(cString: buffer)
        guard let data = jsonStr.data(using: .utf8),
              let arr = try? JSONSerialization.jsonObject(with: data) as? [[String: Any]]
        else { return nil }

        return arr
    }

    /// Download an LLM model. Blocking — call from background thread.
    func downloadLLMModel(_ filename: String) -> Bool {
        let result = filename.withCString { ptr in
            dimmy_download_llm_model(ptr)
        }
        if result != 0 {
            print("[DimmyCore] ERROR: downloadLLMModel(\(filename)) failed with code \(result)")
        }
        return result == 0
    }

    /// Check if an LLM model file exists locally.
    func llmModelExists(_ filename: String) -> Bool {
        filename.withCString { ptr in
            dimmy_llm_model_exists(ptr) == 1
        }
    }

    // MARK: - Transcription History

    /// Save a transcript to history. Returns the transcript ID, or -1 on error.
    @discardableResult
    func historySave(text: String, language: String, duration: Double) -> Int32 {
        text.withCString { textPtr in
            language.withCString { langPtr in
                dimmy_history_save(textPtr, langPtr, duration)
            }
        }
    }

    /// Get recent transcripts as JSON array.
    func historyRecent(limit: Int32) -> [[String: Any]]? {
        let bufLen = Self.historyBufferSize
        let buffer = UnsafeMutablePointer<CChar>.allocate(capacity: Int(bufLen))
        defer { buffer.deallocate() }
        buffer[0] = 0

        let written = dimmy_history_recent(limit, buffer, bufLen)
        guard written > 0 else { return nil }

        let jsonStr = String(cString: buffer)
        guard let data = jsonStr.data(using: .utf8),
              let arr = try? JSONSerialization.jsonObject(with: data) as? [[String: Any]]
        else { return nil }

        return arr
    }

    /// Search transcripts via full-text search. Returns JSON array.
    func historySearch(query: String, limit: Int32) -> [[String: Any]]? {
        let bufLen = Self.historyBufferSize
        let buffer = UnsafeMutablePointer<CChar>.allocate(capacity: Int(bufLen))
        defer { buffer.deallocate() }
        buffer[0] = 0

        let written = query.withCString { qPtr in
            dimmy_history_search(qPtr, limit, buffer, bufLen)
        }
        guard written > 0 else { return nil }

        let jsonStr = String(cString: buffer)
        guard let data = jsonStr.data(using: .utf8),
              let arr = try? JSONSerialization.jsonObject(with: data) as? [[String: Any]]
        else { return nil }

        return arr
    }

    /// Delete a transcript by ID. Returns true on success.
    @discardableResult
    func historyDelete(id: Int32) -> Bool {
        dimmy_history_delete(id) == 0
    }

    /// Get history stats as JSON dictionary.
    func historyStats() -> [String: Any]? {
        let bufLen = Self.bufferSize
        let buffer = UnsafeMutablePointer<CChar>.allocate(capacity: Int(bufLen))
        defer { buffer.deallocate() }
        buffer[0] = 0

        let written = dimmy_history_stats(buffer, bufLen)
        guard written > 0 else { return nil }

        let jsonStr = String(cString: buffer)
        guard let data = jsonStr.data(using: .utf8),
              let dict = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        else { return nil }

        return dict
    }
}

// MARK: - Event Callback (C function, called from Rust)

/// Global C callback function registered with Rust. Receives JSON event strings.
/// Dispatches to AppState on the main thread.
private func dimmyEventHandler(_ jsonPtr: UnsafePointer<CChar>) {
    let jsonStr = String(cString: jsonPtr)

    guard let data = jsonStr.data(using: .utf8),
          let dict = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
          let event = dict["event"] as? String
    else {
        print("[DimmyCore] WARNING: received unparseable event (\(jsonStr.count) chars)")
        return
    }

    let payload = dict["payload"] as? [String: Any] ?? [:]

    DispatchQueue.main.async {
        let appState = AppState.shared
        handleEvent(event: event, payload: payload, appState: appState)
    }
}

/// Handle a single event from Rust and update AppState accordingly.
@MainActor
private func handleEvent(event: String, payload: [String: Any], appState: AppState) {
    switch event {
    case "recording_started":
        // Recording state is set by HotkeyManager before calling startRecording
        // New session: a prior live-typed one must not suppress this paste.
        appState.streamingDictationActive = false

    case "status":
        // Only while a dictation/command cycle is actually in flight.
        // HotkeyManager moves the pill to .transcribing BEFORE calling the
        // core, so a real cycle is never .idle here — but the Command Mode
        // wizard and the Settings model test call dimmy_command_transform
        // directly, with their own UI and no pill cycle to end. Those emit
        // the same "processing" status, which used to strand the pill on
        // "Processing…" forever: nothing ever set it back.
        if case .idle = appState.recordingState {
            break
        }
        if case .error = appState.recordingState {
            break
        }
        if let state = payload["state"] as? String {
            switch state {
            case "transcribing":
                appState.recordingState = .transcribing
            case "processing":
                appState.recordingState = .processing
            default:
                break
            }
        }

    case "transcript_ready":
        if let text = payload["text"] as? String {
            appState.lastTranscript = text
        }
        // dimmy_stop_recording saved the history row before emitting this.
        appState.historyTick += 1
        // Re-read config so the cumulative word/speaking-time counters
        // shown in Home stay in sync after every successful transcription.
        // The Rust core writes the updated stats to config inside
        // `dimmy_stop_recording`; we just pull them back into AppState.
        if let cfg = DimmyCore.shared.getConfig() {
            appState.loadFromRustConfig(cfg)
        }

    case "style_changed":
        if let style = payload["style"] as? String {
            appState.llmStyle = style
        }

    case "tone_changed":
        if let tone = payload["tone"] as? String {
            appState.llmTone = tone
        }

    case "chunk_progress":
        if let current = payload["current"] as? Int,
           let total = payload["total"] as? Int {
            appState.chunkProgress = (current, total)
        }

    case "error":
        if let message = payload["message"] as? String {
            // The four sources below bring their own banner; every other
            // error gets the one `showError` builds from the message.
            let ownBanner = ["stt", "llm", "recap", "capture"]
                .contains(payload["source"] as? String ?? "")
            appState.showError(message, toast: !ownBanner)
            print("[DimmyCore] error event: \(message)")
            // Structured failures (payload carries `source`) also get a
            // toast. The transient error state alone proved invisible
            // (2026-07-04: four Groq HTTP 403 in a row on Win, retried
            // blind). Win parity: AppViewModel.CoreFailure ->
            // DictNotificationService.ShowTranscriptionFailed.
            let source = payload["source"] as? String ?? ""
            if source == "stt" || source == "llm" || source == "recap" {
                let rawProvider = payload["provider"] as? String ?? ""
                let fallbackName = source == "stt" ? "Cloud STT" : "the LLM provider"
                let provider = (rawProvider.isEmpty || rawProvider == "other")
                    ? fallbackName : rawProvider
                let hint: String
                switch payload["category"] as? String ?? "" {
                case "auth":
                    hint = "Check your API key in Settings, Providers and keys."
                case "rate_limit":
                    hint = "Provider limit reached. Wait a moment and retry. A subscription limit can take hours to reset."
                case "network", "timeout":
                    hint = "Check your internet connection."
                case "model_load":
                    hint = "The local model failed to load. Re-download it in Settings."
                // Groq answers 413 both for an oversized request and for a
                // spent per-minute allowance; we do not read the response
                // body to tell them apart, so one line covers both.
                case "too_large":
                    hint = "The request was too large, or over the provider's per-minute limit. Wait a moment, or shorten the text."
                default:
                    hint = "Details are in the log."
                }
                // The dictation survives an LLM failure -- the core pastes
                // the raw transcript -- so that toast names what did not
                // happen rather than announcing a loss.
                if source == "llm" {
                    DictToastWindow.show(
                        kind: .error,
                        title: "Text not cleaned up (\(provider))",
                        body: "\(message). \(hint) Your transcript was pasted unchanged.")
                } else if source == "recap" {
                    // The transcript is already on disk; only the summary
                    // is missing, and it can be re-run. Say that rather
                    // than let the user think the meeting was lost.
                    DictToastWindow.show(
                        kind: .error,
                        title: "Recap failed (\(provider))",
                        body: "\(message). \(hint) The transcript is saved - you can run the recap again.")
                } else {
                    DictToastWindow.show(
                        kind: .error,
                        title: "Transcription failed (\(provider))",
                        body: "\(message). \(hint)")
                }
            }
            // A muted mic / wrong input device: the core emits source:"capture"
            // so the user is told instead of a silent dictation failing blind.
            if source == "capture" {
                DictToastWindow.show(
                    kind: .error,
                    title: "No audio captured",
                    body: message)
            }
        }

    case "recording_cancelled":
        appState.recordingState = .idle

    case "dictation_phase":
        appState.micLive = (payload["phase"] as? String) != "recording"

    case "dictation_mic_live":
        appState.micLive = true

    case "dictation.long_warning":
        // Core hit the 5 min soft threshold on a single dictation. A pill
        // dictation buffers unbounded audio (no draining worker), so nudge
        // toward Meeting mode without interrupting the recording.
        // Guarded on a live dictation: the core-side race that let this
        // fire during a >10-min MEETING stop is fixed at the source, but
        // a spurious event must never overwrite lastError with dictation
        // advice mid-meeting-wrap-up (defense in depth, 2026-07-03).
        guard appState.isRecording && !appState.meetingActive else { break }
        appState.lastError = "You have been dictating for a while. For long recordings, Meeting mode is the better tool."
        // Win parity: DictNotificationService.ShowLongDictationWarning.
        DictToastWindow.show(
            kind: .workflowHint,
            title: "Long dictation",
            body: "You have been dictating for a while. For long recordings, Meeting mode is the better tool.")

    case "dictation.max_duration":
        // Core hit the 10 min hard cap. Stop it like a normal hotkey stop
        // (transcribes + pastes what was said), which bounds the otherwise
        // unbounded dictation buffer, then nudge toward Meeting mode.
        // Same defense-in-depth guard as long_warning above.
        guard appState.isRecording && !appState.meetingActive else { break }
        print("[DimmyCore] dictation.max_duration — auto-stopping the runaway dictation")
        DispatchQueue.main.async {
            HotkeyManager.shared.stopToggleRecording()
            appState.lastError = "Dictation stopped at 10 min. Dimmy transcribed what you said. For long recordings, use Meeting mode."
            // Win parity: DictNotificationService.ShowLongDictationCapped.
            DictToastWindow.show(
                kind: .workflowHint,
                title: "Dictation stopped at 10 min",
                body: "Dimmy stopped and transcribed what you said. For long recordings, use Meeting mode.")
        }

    case "hotkey_recorder":
        // The open ShortcutRecorderSheet filters by target.
        NotificationCenter.default.post(name: .dimmyHotkeyRecorder, object: nil, userInfo: payload)

    case "meeting_state":
        // Replaces the 0.5 s `meetingStatePollTimer` on PillWindowController.
        // Rust emits this exactly once per state transition (start /
        // pause / resume / stop), so we get instant updates with zero
        // idle CPU. See CLAUDE.md "No FFI-state polling rule".
        let active = (payload["active"] as? Bool) ?? false
        let paused = (payload["paused"] as? Bool) ?? false
        if appState.meetingActive != active { appState.meetingActive = active }
        if appState.meetingIsPaused != paused { appState.meetingIsPaused = paused }

    case "gpu_fallback_cpu":
        // 10-30x slower, and the only other sign is a log line.
        let sticky = (payload["sticky"] as? Bool) ?? false
        DictToastWindow.show(
            kind: .workflowHint,
            title: "Running on the CPU",
            body: sticky
                ? "Local transcription aborted twice while starting the GPU, so it now runs on the CPU. Updating your graphics driver makes it try again."
                : "The last run stopped while starting the GPU, so this session uses the CPU. Restart Dimmy to try the GPU again.")

    case "stt_backend_fallback":
        // The picked local engine has no model on disk and the core used
        // whisper. Saying so beats handing back a transcript from an
        // engine the user did not choose.
        if let requested = payload["requested"] as? String {
            let name: String
            switch requested {
            case "parakeet": name = "Parakeet"
            case "qwen": name = "Qwen3-ASR"
            case "whistle": name = "Whistle"
            case "nemotron": name = "Nemotron"
            default: name = requested
            }
            DictToastWindow.show(
                kind: .workflowHint,
                title: "Used Whisper instead",
                body: "\(name) is selected but not downloaded. Download it in Settings, Voice to use it.")
        }

    case "telegram_state":
        // Single source of truth for the login state machine + pending
        // badge. Drives the Settings card + the connect sheet.
        appState.telegramPhase = payload["phase"] as? String ?? "disabled"
        appState.telegramAccount = payload["account"] as? String ?? ""
        appState.telegramPending = payload["pending"] as? Int ?? 0

    case "telegram_qr":
        if let size = payload["size"] as? Int,
           let modules = payload["modules"] as? String,
           size > 0, modules.utf8.count == size * size {
            appState.telegramQrSize = size
            appState.telegramQrModules = modules
        }

    case "telegram_pending":
        // A new audio landed in Saved Messages. Hand to the orchestrator
        // (auto-process, or a one-at-a-time nudge).
        if let msgId = payload["msg_id"] as? Int {
            let filename = payload["filename"] as? String ?? ""
            let size = (payload["size"] as? Int).map { Int64($0) } ?? 0
            let isBacklog = payload["backlog"] as? Bool ?? false
            TelegramService.shared.onPending(
                msgId: Int32(msgId), filename: filename,
                sizeBytes: size, isBacklog: isBacklog)
        }

    case "telegram_audio":
        // The worker finished downloading. Run transcribe + recap.
        if let msgId = payload["msg_id"] as? Int,
           let path = payload["path"] as? String {
            let filename = payload["filename"] as? String ?? ""
            TelegramService.shared.onAudioReady(
                msgId: Int32(msgId), path: path, filename: filename)
        }

    case "telegram_error":
        let message = payload["message"] as? String ?? "Telegram error"
        appState.telegramError = message
        print("[DimmyCore] telegram_error: \(message)")
        // The inline text lives in Settings; a download that fails or a
        // session Telegram closed arrives while Settings is shut.
        DictToastWindow.show(kind: .error, title: "Telegram", body: message)

    case "coreml_prepare":
        if let file = payload["filename"] as? String,
           let state = payload["state"] as? String {
            appState.coremlPrepareState[file] = state
            // One encoder serves every quantisation of an architecture, and the
            // work is reported under whichever model started it. Key it by the
            // bundle too, or the row for a sibling quant never hears that its
            // encoder is ready (2026-09-22: q5 finished, q8 kept spinning).
            if let bundle = payload["bundle"] as? String, !bundle.isEmpty {
                appState.coremlPrepareState[bundle] = state
            }
        }

    case "model_download_progress":
        if let downloaded = payload["downloaded"] as? Int,
           let total = payload["total"] as? Int,
           total > 0 {
            appState.modelDownloadProgress = Double(downloaded) / Double(total)
            // Carry WHICH file this is. Without it a view can only show the
            // last number that arrived, whatever model it belonged to.
            appState.modelDownloadFilename = payload["filename"] as? String ?? ""
        }

    case "llm_model_download_progress":
        if let downloaded = payload["downloaded"] as? Int,
           let total = payload["total"] as? Int,
           total > 0 {
            appState.llmModelDownloadProgress = Double(downloaded) / Double(total)
            appState.llmModelDownloadFilename = payload["filename"] as? String ?? ""
        }

    // Same {downloaded,total} shape, one bar per engine.
    case "parakeet_bundle_download_progress", "whistle_download_progress",
         "nemotron_download_progress":
        if let downloaded = payload["downloaded"] as? Int,
           let total = payload["total"] as? Int,
           total > 0 {
            let engine = event == "whistle_download_progress" ? "whistle"
                : event == "nemotron_download_progress" ? "nemotron" : "parakeet"
            appState.bundleDownloadProgress[engine] = Double(downloaded) / Double(total)
        }

    case "diarization_download_progress":
        if let downloaded = payload["downloaded"] as? Int,
           let total = payload["total"] as? Int,
           total > 0 {
            appState.diarizationDownloadProgress = Double(downloaded) / Double(total)
        }

    case "model_download":
        if let job = ModelDownloadJob(payload) {
            appState.modelDownloads[job.id] = job
            if job.state == "done" || job.state == "deleted" { appState.modelFilesChanged += 1 }
        }

    case "qwen_asr_download_progress":
        // The numbers cover the PAIR of files, so the bar does not
        // restart when the projector starts downloading.
        if let downloaded = payload["downloaded"] as? Int,
           let total = payload["total"] as? Int,
           total > 0 {
            appState.qwenDownloadProgress = Double(downloaded) / Double(total)
        }

    case "file_transcribe_progress":
        // Emitted between chunks by dimmy_transcribe_file. Drives the
        // determinate progress bar on Settings → Home → Transcribe a file.
        let processed = (payload["processed_secs"] as? Double) ?? 0
        let total = (payload["total_secs"] as? Double) ?? 0
        let percent = (payload["percent"] as? Double) ?? 0
        let chunkIndex = (payload["chunk_index"] as? Int) ?? 0
        let chunkTotal = (payload["chunk_total"] as? Int) ?? 0
        appState.fileTranscribeProgress = FileTranscribeProgress(
            processedSecs: processed,
            totalSecs: total,
            percent: percent,
            chunkIndex: chunkIndex,
            chunkTotal: chunkTotal,
            stage: payload["stage"] as? String
        )

    case "llm_stream":
        // Recap/command text as the model writes it. Payload:
        //   { "phase": "start" | "delta" | "thinking" | "end",
        //     "delta": "<new text>" }
        // OpenAI-compatible, Anthropic and Claude Code all stream;
        // Gemini-native still answers in one shot and never sends this.
        let phase = (payload["phase"] as? String) ?? ""
        let delta = (payload["delta"] as? String) ?? ""
        // Only recaps feed the meeting's live recap card: a command-mode
        // answer used to land there too. `end` is now sent on every exit.
        if let purpose = payload["purpose"] as? String, purpose != "recap" { break }
        if phase == "start" {
            // The recap is live now, so the backlog wait is over.
            appState.meetingFinishingTranscription = false
            appState.llmStreamText = ""
            appState.llmThinkingText = ""
            // A meeting window opened LATER needs to know a stream is
            // live: the deltas it missed are already in llmStreamText,
            // but nothing said whether the recap is still running or
            // finished minutes ago.
            appState.llmStreamActive = true
        } else if phase == "delta" {
            appState.llmStreamText += delta
        } else if phase == "thinking" {
            // Reasoning is progress, never recap content — kept in its own
            // property so it can never reach the answer. Bounded tail: a long
            // recap thinks for tens of KB and only the last lines matter.
            let combined = appState.llmThinkingText + delta
            appState.llmThinkingText = combined.count > 4000
                ? String(combined.suffix(4000)) : combined
        } else if phase == "end" {
            // The end phase was ignored until now. Without it a window
            // opening later cannot tell a live stream from one that
            // finished, and would attach to a recap long over.
            appState.llmStreamActive = false
        }

    case "stt_chunk":
        // Rust core emits this when chunk_streaming is on AND the
        // active local backend is Parakeet. Payload schema:
        //   { "delta": "<new text>", "cumulative": "<full text>",
        //     "is_final": <bool> }
        // CaptionWindowController watches the publishers below.
        let delta = (payload["delta"] as? String) ?? ""
        let cumulative = (payload["cumulative"] as? String) ?? ""
        let isFinal = (payload["is_final"] as? Bool) ?? false
        appState.liveCaptionDelta = delta
        appState.liveCaptionCumulative = cumulative
        appState.liveCaptionIsFinal = isFinal
        appState.liveCaptionTick &+= 1

        // Whitelist, same as Windows: a new streaming engine is inert (captions
        // only, full paste at stop) until its name is added here.
        let engine = (payload["engine"] as? String) ?? ""
        if engine == "deepgram" || engine == "openai" || engine == "local-stream" {
            appState.streamingDictationActive = true
            let backspace = (payload["backspace"] as? Int) ?? 0
            if backspace > 0 || !delta.isEmpty {
                TextInjector.shared.typeStreamed(delta: delta, backspace: backspace)
            }
        }

    case "meeting_finishing_transcription":
        // The audio is already finalized; the core is draining the
        // transcriber's backlog before the recap can be dispatched. Without
        // this the Processing view claims "Generating recap with LLM..."
        // for up to 90 s before any recap exists — measured at exactly 90 s
        // with 42 windows outstanding (2026-09-04).
        appState.meetingFinishingTranscription = true

    case "meeting_transcription_behind":
        // The machine cannot transcribe as fast as it records, so the core
        // is dropping windows. Emitted ONCE per meeting, while it is still
        // running, because at stop time it is too late to change engine.
        // The RECORDING is unaffected by construction: capture and
        // transcription run on separate threads precisely so this stays a
        // transcript problem. Payload: { "engine": "whisper" | "parakeet" |
        // "cloud", "elapsed_secs": <u64> }
        let engine = (payload["engine"] as? String) ?? ""
        let hint: String
        switch engine {
        case "whisper":
            hint = "Try Parakeet or a smaller model in Settings, Transcription."
        case "parakeet":
            hint = "Try a cloud provider in Settings, Transcription."
        case "cloud":
            hint = "Check your connection, or switch to a local model."
        default:
            hint = "Try a lighter model in Settings, Transcription."
        }
        NSLog("[DimmyCore] transcription behind (engine=\(engine)) — recording unaffected")
        DictToastWindow.show(
            kind: .error,
            title: "Transcription is falling behind",
            body: "Your recording is safe and continues normally. \(hint) "
                + "You can also regenerate the transcript from the audio after the meeting.")

    case "stt_stream_failed":
        // The realtime socket failed mid-dictation. The dictation goes on
        // and is transcribed at stop; before this the text just stopped.
        NSLog("[DimmyCore] live typing stopped: realtime connection failed")
        DictToastWindow.show(
            kind: .error,
            title: "Live typing stopped",
            body: "The connection dropped. Keep talking: the whole dictation is transcribed when you "
                + "finish, and the full text is in History.")

    case "meeting_transcription_unavailable":
        // The meeting's transcriber produces no text: the engine could not
        // start (Nemotron refused for memory, 2026-11-09) or windows fail in
        // a row. Once per transition; the recording continues regardless.
        // Payload: { dir, engine, reason, elapsed_secs }; reason codes from
        // core/src/transcriber_health.rs.
        let engine = (payload["engine"] as? String) ?? ""
        let reason = (payload["reason"] as? String) ?? ""
        NSLog("[DimmyCore] transcription unavailable (engine=\(engine), reason=\(reason)), recording unaffected")
        DictToastWindow.show(
            kind: .error,
            title: TranscriptHealthText.unavailableTitle,
            body: TranscriptHealthText.unavailableBody(engine: engine, reason: reason))

    case "meeting_transcription_recovered":
        NSLog("[DimmyCore] transcription recovered")
        DictToastWindow.show(
            kind: .alreadyPresent,
            title: TranscriptHealthText.recoveredTitle,
            body: TranscriptHealthText.recoveredBody)

    case "nemotron_gpu_limited":
        // Win parity: DictNotificationService.ShowGpuLimited.
        NSLog("[DimmyCore] the GPU is held back by a power limit")
        DictToastWindow.show(
            kind: .error,
            title: "The GPU is held back by a power limit",
            body: "The live transcript may fall behind. Your recording is safe. "
                + "Check that the charger is connected.")

    case "nemotron_cpu_fallback":
        NSLog("[DimmyCore] Nemotron fell back to the CPU engine")
        DictToastWindow.show(
            kind: .error,
            title: "Nemotron is running on the CPU",
            body: "It could not load on the GPU, so transcription is slower and speakers "
                + "may appear only after the meeting. Close some programs and restart Dimmy.")

    case "meeting_chunk":
        // Emitted by the Rust meeting worker every time it processes
        // a chunk (~15 s cadence). MeetingViewModel listens to the
        // published mirror so its live-transcript view updates as
        // chunks land — no transcripts.txt polling needed.
        // Payload:
        //   { "dir": "<abs path>", "speaker": "mic" | "system",
        //     "elapsed_ms": <u64>, "chunk_count": <u32>,
        //     "line": "[  12000 ms] [mic] hello\n" }
        let dir = (payload["dir"] as? String) ?? ""
        let speaker = (payload["speaker"] as? String) ?? ""
        let line = (payload["line"] as? String) ?? ""
        let chunkCount = (payload["chunk_count"] as? Int) ?? 0
        // Drop events from a stale recording — happens briefly when
        // the user starts a new meeting before the previous worker
        // has fully drained.
        if !appState.meetingActiveDir.isEmpty
            && appState.meetingActiveDir != dir {
            break
        }
        if appState.meetingActiveDir.isEmpty {
            appState.meetingActiveDir = dir
        }
        appState.meetingLiveTranscript.append(line)
        appState.meetingChunkCount = chunkCount
        appState.meetingLastChunkSpeaker = speaker
        appState.meetingChunkTick &+= 1

    case "meeting_partial":
        // An empty text means the sentence closed and arrives as a
        // `meeting_chunk` line.
        let dir = (payload["dir"] as? String) ?? ""
        let track = (payload["track"] as? String) ?? ""
        if !appState.meetingActiveDir.isEmpty && appState.meetingActiveDir != dir {
            break
        }
        appState.meetingLivePartials[track] = (payload["text"] as? String) ?? ""

    case "call_detected":
        let app = payload["app"] as? String
        let since = (payload["since_seconds"] as? Int) ?? 0
        appState.onCallDetected(app: app, sinceSecs: since)

    case "call_detected_preexisting":
        let app = payload["app"] as? String
        let since = (payload["since_seconds"] as? Int) ?? 0
        appState.onCallDetectedPreexisting(app: app, sinceSecs: since)

    case "call_ended":
        let app = payload["app"] as? String
        appState.onCallEnded(app: app)

    case "meeting.stop_suggested":
        let app = payload["app"] as? String
        let inactive = (payload["inactive_for_secs"] as? Int) ?? 0
        appState.onCallStopSuggested(app: app, inactiveSecs: inactive)

    default:
        print("[DimmyCore] unhandled event: \(event)")
    }
}

/// What to tell the user when a meeting's transcriber produces no text.
/// Mirror of Windows `Helpers/TranscriptHealthText.cs`: same reason codes
/// (core/src/transcriber_health.rs), same sentences.
enum TranscriptHealthText {
    static func engineName(_ engine: String) -> String {
        switch engine {
        case "nemotron": return "Nemotron"
        case "parakeet": return "Parakeet"
        case "whisper": return "Whisper"
        case "whistle": return "Whistle"
        case "cloud": return "the cloud provider"
        default: return "the transcription engine"
        }
    }

    static func cause(engine: String, reason: String) -> String {
        switch reason {
        case "not_enough_memory": return "There is not enough free memory to load \(engineName(engine))."
        case "model_missing": return "The \(engineName(engine)) model is not downloaded."
        case "no_api_key": return "There is no API key for the transcription provider."
        case "auth": return "The transcription provider refused the API key."
        case "network": return "The transcription provider cannot be reached."
        case "rate_limit": return "The transcription provider is limiting requests."
        default:
            let name = engineName(engine)
            return name.prefix(1).uppercased() + name.dropFirst() + " returned errors."
        }
    }

    static func hint(reason: String) -> String {
        switch reason {
        case "not_enough_memory": return "Close some programs, then use Regenerate transcript after the meeting."
        case "model_missing": return "Download it in Settings, Transcription, then use Regenerate transcript."
        case "no_api_key", "auth": return "Check the key in Settings, Providers, then use Regenerate transcript."
        case "network": return "Check your connection. Regenerate transcript can redo it after the meeting."
        default: return "Regenerate transcript can redo it after the meeting."
        }
    }

    static let unavailableTitle = "Transcription stopped"
    static func unavailableBody(engine: String, reason: String) -> String {
        "\(cause(engine: engine, reason: reason)) Your recording is safe and continues. \(hint(reason: reason))"
    }
    static let recoveredTitle = "Transcription resumed"
    static let recoveredBody =
        "The transcript continues from here. Regenerate transcript after the meeting fills the gap."

    /// `transcript.status` / `.reason` / `.engine` from a meeting's meta.json.
    static func readMeta(dir: String) -> (status: String?, reason: String?, engine: String?) {
        let t = metaObject(dir: dir, "transcript")
        return (t?["status"] as? String, t?["reason"] as? String, t?["engine"] as? String)
    }

    /// `recap.status` / `recap.reason` from meta.json: saved, pending,
    /// failed, or nil for a meeting with no record of one.
    static func readRecap(dir: String) -> (status: String?, reason: String?) {
        let r = metaObject(dir: dir, "recap")
        return (r?["status"] as? String, r?["reason"] as? String)
    }

    /// The Notion page the recap went to, or nil when it was never sent.
    static func notionPageUrl(dir: String) -> String? {
        metaObject(dir: dir, "notion")?["page_url"] as? String
    }

    /// What the Done view says in place of a recap that failed. Win parity.
    static func recapFailed(reason: String?) -> String {
        guard let reason, !reason.trimmingCharacters(in: .whitespaces).isEmpty else {
            return "The recap failed. Use Regenerate recap to try again."
        }
        return "The recap failed: \(reason). Use Regenerate recap to try again."
    }

    private static func metaObject(dir: String, _ name: String) -> [String: Any]? {
        let url = URL(fileURLWithPath: dir).appendingPathComponent("meta.json")
        guard let data = try? Data(contentsOf: url),
              let root = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        else { return nil }
        return root[name] as? [String: Any]
    }

    /// The summary shown when a meeting stops with no transcript. A failed
    /// engine is named; only a genuinely silent meeting talks about speech.
    static func emptyMeetingSummary(dir: String) -> String {
        let meta = readMeta(dir: dir)
        switch meta.status {
        case "failed":
            return "No transcript. \(cause(engine: meta.engine ?? "", reason: meta.reason ?? "")) The audio is saved: use Regenerate transcript."
        case "silent":
            return "Nothing was recorded, no speech was detected. Try moving closer to the microphone, checking input device settings, or recording for longer."
        case "empty":
            return "No transcript: the recording is too short."
        default:
            return "No transcript was produced. Use Regenerate transcript to transcribe the audio."
        }
    }
}

extension Notification.Name {
    /// One `hotkey_recorder` event from the core; userInfo = its payload.
    static let dimmyHotkeyRecorder = Notification.Name("dimmyHotkeyRecorder")
}
