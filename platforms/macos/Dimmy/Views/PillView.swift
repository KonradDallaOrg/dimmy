import SwiftUI

// MARK: - Border style helpers

enum BorderStyle {
    case rainbow, blue, green, purple, orange, accent, none

    static func from(_ string: String) -> BorderStyle {
        switch string.lowercased() {
        case "rainbow": return .rainbow
        case "blue", "blue pulse": return .blue
        case "green": return .green
        case "purple": return .purple
        case "orange": return .orange
        // The macOS accent colour (System Settings > Appearance); Windows
        // uses its own accent for the same value.
        case "accent": return .accent
        case "none": return .none
        default: return .rainbow
        }
    }

    func borderStroke(phase: Double) -> some ShapeStyle {
        // This method is not used directly — see borderView helper below
        AnyShapeStyle(Color.clear)
    }

    var solidColor: Color {
        switch self {
        case .rainbow: return .white // not used for rainbow
        case .blue: return .blue
        case .green: return .green
        case .purple: return .purple
        case .orange: return .orange
        case .accent: return Color(nsColor: .controlAccentColor)
        case .none: return .clear
        }
    }

    var glowColor: Color {
        switch self {
        case .rainbow: return .white // will use phase-based glow
        case .blue: return .blue
        case .green: return .green
        case .purple: return .purple
        case .orange: return .orange
        case .accent: return Color(nsColor: .controlAccentColor)
        case .none: return .clear
        }
    }
}

// MARK: - Translate-to language list (kept in sync with MacOutputPage / Windows)

/// (config key, two-letter pill label, full display name).
/// Empty key = no translation, shown as `—` to give the user a hit target
/// to scroll back to off without making the indicator disappear.
let PillTranslateLanguages: [(key: String, short: String, display: String)] = [
    ("",   "—",  "No translation"),
    ("it", "IT", "Italiano"),
    ("en", "EN", "English"),
    ("es", "ES", "Español"),
    ("fr", "FR", "Français"),
    ("de", "DE", "Deutsch"),
    ("pt", "PT", "Português"),
]

// MARK: - Scroll wheel detector
//
// SwiftUI on macOS doesn't expose mouse-wheel events at the View level,
// so we drop in a tiny NSView that forwards scrollWheel events upward.
// Keep it transparent and overlay it on the target hit area.

private struct ScrollWheelCatcher: NSViewRepresentable {
    let onScroll: (CGFloat) -> Void

    func makeNSView(context: Context) -> ScrollableNSView {
        let v = ScrollableNSView()
        v.onScroll = onScroll
        return v
    }

    func updateNSView(_ view: ScrollableNSView, context: Context) {
        view.onScroll = onScroll
    }

    final class ScrollableNSView: NSView {
        var onScroll: ((CGFloat) -> Void)?

        override func scrollWheel(with event: NSEvent) {
            // Use precise (trackpad) delta when available, fall back to deltaY.
            let dy = event.hasPreciseScrollingDeltas
                ? event.scrollingDeltaY
                : event.deltaY
            if abs(dy) > 0.1 {
                onScroll?(dy)
            } else {
                super.scrollWheel(with: event)
            }
        }

        /// Be transparent to *every* event type except scrollWheel. Without
        /// this the catcher would steal mouseEntered/Exited and SwiftUI's
        /// `.onHover` would oscillate, making the pill jitter while the
        /// user tries to land a scroll on the small dot.
        override func hitTest(_ point: NSPoint) -> NSView? {
            guard NSApp.currentEvent?.type == .scrollWheel else { return nil }
            return self
        }
    }
}

struct PillView: View {
    @ObservedObject var appState: AppState
    @State private var isHovering = false
    @State private var borderPhase: Double = 0
    /// Set when the recording view appears, like Win `_recordingStartTime`.
    @State private var recordingStart = Date()
    @StateObject private var rotation = PillRotationDriver()
    @State private var showCheckmark = false
    @State private var introPhase: Double = 0

    /// Tooltip text shown briefly after a scroll-cycle on the language /
    /// style indicators. Cleared by `tooltipHideTask` after ~1.5s.
    @State private var scrollTooltip: String? = nil
    @State private var tooltipHideTask: Task<Void, Never>? = nil
    /// Throttle scroll-cycle events so a single trackpad swipe doesn't
    /// blow through 5 languages in one gesture (matches Windows 250ms).
    @State private var lastScrollAt: Date = .distantPast
    /// Debounce hover-out: SwiftUI's `.onHover` reports `false` for a
    /// single frame on every mouse-move while the cursor is still inside
    /// the pill — buffering the false for ~80 ms collapses those blips
    /// into no-ops while keeping a genuine exit feeling instant.
    @State private var hoverExitTask: Task<Void, Never>? = nil
    /// The idle item under the pointer (mic / lang / style / keys): it gets
    /// the round highlight and its tip shows above the pill while hovered.
    @State private var hoverItem: String? = nil
    @Environment(\.colorScheme) private var colorScheme

    /// One height for every shape (circle and capsule), so no state makes
    /// the pill bigger than the idle circle. Mirror of Win CircleSize.
    nonisolated static let pillHeight: CGFloat = 32
    private var pillHeight: CGFloat { Self.pillHeight }

    private static let readyGreen = Color(red: 0x4a / 255.0, green: 0xde / 255.0, blue: 0x80 / 255.0)
    private static let commandAmber = Color(red: 1.0, green: 0x9F / 255.0, blue: 0x0A / 255.0)
    private static let sky = Color(red: 0x38 / 255.0, green: 0xbd / 255.0, blue: 0xf8 / 255.0)
    private static let aiPurple = Color(red: 0xa8 / 255.0, green: 0x55 / 255.0, blue: 0xf7 / 255.0)
    private static let errorRed = Color(red: 0xef / 255.0, green: 0x44 / 255.0, blue: 0x44 / 255.0)
    private static let sparkle = Color(red: 0xc0 / 255.0, green: 0x84 / 255.0, blue: 0xfc / 255.0)

    private var activeBorderStyle: BorderStyle {
        BorderStyle.from(appState.borderStyle)
    }

    /// When a meeting is recording in the background and the dictation
    /// pipeline is otherwise idle, the pill should still show the
    /// recording view + Stop button (mirror of Win pill behaviour).
    /// We synthesise a `.recording(.toggle)` state when the FFI reports
    /// an active meeting and no dictation is in flight.
    private var effectiveState: RecordingState {
        if appState.meetingActive, case .idle = appState.recordingState {
            return .recording(.toggle)
        }
        return appState.recordingState
    }

    private var activeWaveformStyle: WaveformStyle {
        WaveformStyle.from(appState.waveformStyle)
    }

    /// Where to anchor the (size-to-content) pill inside the larger panel.
    /// The panel is fixed-size so the glow/shadow has room; the pill itself
    /// is only as wide as its content. If we let it center inside the panel
    /// it visually drifts away from the chosen screen corner. Aligning the
    /// pill body to the matching corner pulls it flush against the edge.
    /// Tooltip flips above the pill when the user parked it at the bottom
    /// of the screen — otherwise the bubble would render off-screen.
    private var dock: String { appState.pillDock }
    /// Docked on the left/right middle: the pill stands vertical.
    private var isVertical: Bool { dock == "left" || dock == "right" }
    private func stackLayout(_ spacing: CGFloat) -> AnyLayout {
        isVertical ? AnyLayout(VStackLayout(spacing: spacing)) : AnyLayout(HStackLayout(spacing: spacing))
    }

    // Split out of the view expressions: inline, the ternaries pushed the
    // type checker past its time limit.
    private var idleWidth: CGFloat? { isVertical ? pillHeight : (isHovering ? nil : pillHeight) }
    private var idleHeight: CGFloat? { isVertical ? (isHovering ? nil : pillHeight) : pillHeight }
    private var idleExtraWidth: CGFloat? { isVertical || isHovering ? nil : 0 }
    private var idleExtraHeight: CGFloat? { !isVertical || isHovering ? nil : 0 }
    private var stackEdge: Edge.Set { isVertical ? .vertical : .horizontal }
    private var tipAlignment: Alignment {
        Alignment(horizontal: tooltipEdge, vertical: isVertical ? .center : (tooltipBelowPill ? .bottom : .top))
    }
    private var tipOffsetY: CGFloat {
        guard isVertical else { return tooltipBelowPill ? 26 : -26 }
        // Level with the hovered item: 22 pt items, 4 pt apart, centred on the pill.
        guard let item = hoverItem, let i = Self.idleItems.firstIndex(of: item) else { return 0 }
        return CGFloat(i) * 26 - CGFloat(Self.idleItems.count - 1) * 13
    }
    private var recordingWidth: CGFloat? { isVertical ? pillHeight : (recordingCompact ? pillHeight : nil) }
    private var recordingHeight: CGFloat? { isVertical ? (recordingCompact ? pillHeight : nil) : pillHeight }

    private var tooltipBelowPill: Bool {
        if dock.hasPrefix("top") { return true }
        if dock.hasPrefix("bottom") { return false }
        switch appState.overlayPosition {
        case "Bottom Left", "Bottom Center", "Bottom Right": return false
        default: return true
        }
    }

    /// The tip lines up with the side the pill is parked on, so a long tip
    /// (a microphone name) grows into the screen, not off the panel edge.
    private var tooltipEdge: HorizontalAlignment {
        // Vertical: the tip goes beside the pill, on the screen-interior side.
        if dock == "left" || dock.hasSuffix("Left") { return isVertical ? .trailing : .leading }
        if dock == "right" || dock.hasSuffix("Right") { return isVertical ? .leading : .trailing }
        if dock == "top" || dock == "bottom" { return .center }
        switch appState.overlayPosition {
        case "Top Left", "Bottom Left": return .leading
        case "Top Center", "Bottom Center": return .center
        default: return .trailing
        }
    }

    private var pillAlignment: Alignment {
        Self.alignment(dock: dock, overlayPosition: appState.overlayPosition)
    }

    /// Where the pill sits inside the larger panel. The controller reads the
    /// same rule to find the pill a drag left behind.
    nonisolated static func alignment(dock: String, overlayPosition: String) -> Alignment {
        switch dock {
        case "left": return .leading
        case "right": return .trailing
        case "top": return .top
        case "bottom": return .bottom
        case "topLeft": return .topLeading
        case "topRight": return .topTrailing
        case "bottomLeft": return .bottomLeading
        case "bottomRight": return .bottomTrailing
        default: break
        }
        switch overlayPosition {
        case "Top Left":      return .topLeading
        case "Top Center":    return .top
        case "Top Right":     return .topTrailing
        case "Bottom Left":   return .bottomLeading
        case "Bottom Center": return .bottom
        case "Bottom Right":  return .bottomTrailing
        default:              return .bottomTrailing
        }
    }

    var body: some View {
        ZStack(alignment: pillAlignment) {
            // Transparent spacer so the ZStack expands to fill the panel —
            // otherwise it sizes to its content and the alignment is moot.
            Color.clear
            switch effectiveState {
            case .idle:
                if Self.showsRecap(state: effectiveState, recapsRunning: appState.recapsRunning) {
                    recapView
                } else if Self.showsBackgroundTranscribe(state: effectiveState,
                                                         transcribesRunning: appState.transcribesRunning) {
                    transcribingView
                } else {
                    idleView
                }
            case .recording(let mode):
                recordingView(mode: mode)
            case .transcribing:
                transcribingView
            case .processing:
                processingView
            case .completing:
                completionView
            case .error(let message):
                errorView(message)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        // Context menu is handled by PillHostingView (NSMenu) — not SwiftUI .contextMenu
        // which doesn't work on borderless NSPanel
        .onChange(of: appState.showPillIntro) { _, show in
            if show {
                introPhase = 0
                withAnimation(.linear(duration: 1.5).repeatForever(autoreverses: false)) {
                    introPhase = 360
                }
                DispatchQueue.main.asyncAfter(deadline: .now() + 2.0) {
                    withAnimation(.easeOut(duration: 0.5)) {
                        appState.showPillIntro = false
                        introPhase = 0
                    }
                }
            }
        }
    }

    // MARK: - Idle State

    private var idleView: some View {
        let layout = stackLayout(isHovering ? 4 : 0)
        return layout {
            micIcon
            // Always present in the layout, but width-collapsed and
            // hidden when not hovered — keeps the HStack rect free of
            // the mid-animation hit-test gaps that an `if` block creates.
            Group {
                languageLabel
                styleIcon
                shortcutIcon
            }
            .frame(width: idleExtraWidth, height: idleExtraHeight)
            .opacity(isHovering ? 1 : 0)
            .clipped()
        }
        // When idle and not hovered (standby), force the pill to a perfect
        // circle (width = height). Hovering re-expands to show the
        // shortcut + language; the .animation modifier downstream
        // smooths the transition. This is purely cosmetic — the
        // recording / transcribing / completing states keep their
        // own shapes, untouched.
        .frame(width: idleWidth, height: idleHeight)
        .padding(stackEdge, isHovering ? 5 : 0)
        // Warning badge sits on the pill itself (not on the larger panel),
        // so it follows the pill wherever the position grid moves it.
        // Borderless: just the orange triangle, no black backdrop.
        .overlay(alignment: .topTrailing) {
            if appState.hotkeyStatus != .installed {
                Button {
                    // One-click hand-off: open Privacy → Accessibility
                    // directly so the user doesn't have to dig through
                    // the system pane. Polling timer in HotkeyManager
                    // picks up the grant within 2 s and re-installs
                    // the event tap automatically.
                    PermissionsManager.shared.openAccessibilitySettings()
                } label: {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .font(.system(size: 11, weight: .bold))
                        .foregroundColor(.orange)
                }
                .buttonStyle(.plain)
                .offset(x: 2, y: -2)
                .help(Self.warningText(for: appState.hotkeyStatus) +
                      " — click to open System Settings")
            }
        }
        // Scroll-cycle tooltip: anchored to the pill (not the panel) so it
        // stays close regardless of where the position grid puts the pill.
        // Flips above the pill when the user has parked it at the bottom
        // of the screen so the bubble stays on-screen.
        .overlay(alignment: tipAlignment) {
            if let text = scrollTooltip ?? hoverItem.map(tipText) {
                Text(text)
                    .font(.system(size: 11, weight: .medium))
                    .foregroundColor(.white)
                    .lineLimit(1)
                    .fixedSize()
                    .padding(.horizontal, 10)
                    .padding(.vertical, 5)
                    .background(
                        Capsule().fill(Color.black.opacity(0.82))
                    )
                    // Vertical: push the tip fully beside the pill, 6 pt off.
                    // Vertical: a zero-width frame pinned to the pill's inner
                    // edge, so the tip grows toward the screen, not off it.
                    // (Alignment guides here were ignored: the tip landed outside.)
                    .frame(width: isVertical ? 0 : nil, alignment: dock == "left" ? .leading : .trailing)
                    .offset(x: isVertical ? (dock == "left" ? 6 : -6) : 0, y: tipOffsetY)
                    .transition(.opacity)
                    .allowsHitTesting(false)
            }
        }
        .background(
            Capsule()
                .fill(.ultraThinMaterial)
                .opacity(isHovering ? 0.95 : 0.5)
        )
        .overlay(
            Capsule()
                .stroke(
                    appState.showPillIntro
                        ? AnyShapeStyle(rainbowGradient(phase: introPhase))
                        : AnyShapeStyle(Color.primary.opacity(0.12)),
                    lineWidth: appState.showPillIntro ? 2 : 1
                )
        )
        .shadow(color: appState.showPillIntro ? phaseGlowColor(phase: introPhase, offset: 0.0) : .clear, radius: 12)
        .shadow(color: appState.showPillIntro ? phaseGlowColor(phase: introPhase, offset: 0.3) : .clear, radius: 8)
        .shadow(color: appState.showPillIntro ? phaseGlowColor(phase: introPhase, offset: 0.6) : .clear, radius: 4)
        // Drive the size animation off the published value, NOT off the
        // toggle site — `withAnimation(...) { isHovering = … }` snapshots
        // the layout mid-flight and forced a re-hit-test that could clear
        // hover. Decoupling animation from the hover signal keeps SwiftUI's
        // hit-testing reading the final size, not the interpolated one.
        .animation(.easeInOut(duration: 0.18), value: isHovering)
        .onContinuousHover(coordinateSpace: .local, perform: idleHover)
    }

    private func pillHover(_ hovering: Bool) {
        if hovering {
            hoverExitTask?.cancel()
            hoverExitTask = nil
            isHovering = true
        } else {
            hoverExitTask?.cancel()
            hoverExitTask = Task { @MainActor in
                // A grace, not a blip filter only: the pill must not close
                // while the pointer crosses a gap or a scroll is under way.
                try? await Task.sleep(nanoseconds: 350_000_000)
                if !Task.isCancelled {
                    isHovering = false
                    hoverItem = nil
                }
            }
        }
    }

    // MARK: - Idle indicators (style dot + language label) — both scroll-cyclable

    /// Always-visible style indicator. When the rewrite is off it stays as
    /// a hollow ring so the user has a hit target to scroll back into a
    /// non-off style. Scroll cycles `llm_style`. In Command Mode the dot
    /// is forced to amber regardless of the rewrite style — a distinct
    /// "you're about to act on a selection, not dictate" cue (mirrors
    /// Win PillWindow.xaml.cs RefreshStyleDot).
    /// One idle item: 22 pt, round highlight while the pointer is on it.
    private func pillItem<Content: View>(_ id: String, @ViewBuilder content: () -> Content) -> some View {
        content()
            .frame(width: 22, height: 22)
            .background(Circle().fill(Color.primary.opacity(hoverItem == id ? 0.1 : 0)))
    }

    /// Idle layout while expanded: 5 pt padding, then 22 pt items 4 pt apart.
    private static let idleItems = ["mic", "lang", "style", "keys"]

    /// One tracker for the whole idle pill: it opens the pill AND finds the
    /// item under the pointer. Per-item `.onHover` inside the pill's own
    /// `.onHover` took the hover away from the pill, which then closed.
    private func idleHover(_ phase: HoverPhase) {
        switch phase {
        case .active(let p):
            pillHover(true)
            guard isHovering else { hoverItem = nil; return }
            // Items run along the pill: down it when vertical.
            let x = (isVertical ? p.y : p.x) - 5
            let slot = Int(floor(x / 26))
            let inside = x >= 0 && x.truncatingRemainder(dividingBy: 26) < 22
            hoverItem = inside && slot < Self.idleItems.count ? Self.idleItems[slot] : nil
        case .ended:
            pillHover(false)
        }
    }

    /// The tip of each idle item, computed live so a scroll never leaves it stale.
    private func tipText(_ id: String) -> String {
        switch id {
        case "mic":
            if appState.commandMode || appState.oneShotCommandPending { return "Command mode (edit selection)" }
            if let dev = appState.selectedDevice, !dev.isEmpty { return dev }
            return "System default"
        case "lang":
            return appState.llmTranslateTo.isEmpty ? "No translation" : "Translate to: \(currentLanguageDisplayName)"
        case "style":
            return appState.llmEnabled && appState.llmStyleEnum != .off ? currentStyleDisplayName : "LLM off"
        case "keys":
            let keys = appState.shortcut.displayString
            return keys.isEmpty ? "No shortcut" : keys
        default:
            return ""
        }
    }

    /// Ready microphone: green, amber in Command Mode (the "you're about to
    /// act on a selection, not dictate" cue — mirrors Win RefreshStyleDot).
    private var micIcon: some View {
        let inCommandMode = appState.commandMode || appState.oneShotCommandPending
        return pillItem("mic") {
            Image(systemName: "mic.fill")
                .font(.system(size: 12, weight: .semibold))
                .foregroundColor(inCommandMode ? Self.commandAmber : Self.readyGreen)
        }
    }

    /// Style icon in the style's colour; darker on the light pill so the
    /// pale colours (yellows) keep their contrast. Scroll cycles `llm_style`.
    private var styleIcon: some View {
        let styleActive = appState.llmEnabled && appState.llmStyleEnum != .off
        let base = styleActive ? appState.llmStyleEnum.color : Color.secondary
        let tint = colorScheme == .light
            ? Color(nsColor: NSColor(base).blended(withFraction: 0.4, of: .black) ?? NSColor(base))
            : base
        return pillItem("style") {
            Image(systemName: Self.styleSymbol(styleActive ? appState.llmStyle : "off"))
                .font(.system(size: 11, weight: .semibold))
                .foregroundColor(tint)
        }
        .overlay(ScrollWheelCatcher { delta in cycleStyle(delta: delta) })
    }

    private static func styleSymbol(_ style: String) -> String {
        switch style {
        case "off": return "xmark"
        case "correct": return "pencil"
        case "summarize": return "list.bullet"
        case "elaborate": return "arrow.up.left.and.arrow.down.right"
        case "comprehensible": return "lightbulb"
        case "professional": return "briefcase"
        case "prompt": return "terminal"
        case "genz": return "face.smiling"
        case "boomer": return "clock.arrow.circlepath"
        case "emoji": return "face.smiling.inverse"
        case "acronyms": return "textformat"
        case "imbruttito": return "exclamationmark.triangle"
        default: return "gearshape"
        }
    }

    /// Translate-to indicator visible only when the pill is expanded.
    /// `—` when no translation, so scrolling can re-enable it.
    private var languageLabel: some View {
        pillItem("lang") {
            Text(currentLanguageShort)
                .font(.system(size: 10, weight: .semibold, design: .rounded))
                .foregroundColor(.primary)
        }
        .overlay(ScrollWheelCatcher { delta in cycleLanguage(delta: delta) })
    }

    /// The shortcut, as a keyboard icon; the keys show in its tip.
    private var shortcutIcon: some View {
        pillItem("keys") {
            Image(systemName: "keyboard")
                .font(.system(size: 11, weight: .medium))
                .foregroundColor(.secondary)
        }
    }

    /// The LLM the next dictation goes through, as the user knows it.
    private var llmLabel: String {
        if appState.llmMode == "local" {
            let m = appState.localLlmModel
            return m.lowercased().hasSuffix(".gguf") ? String(m.dropLast(5)) : m
        }
        let model = appState.llmApiModel
        return appState.llmAuthMethod == "subscription" ? "\(model) (subscription)" : model
    }

    private var currentLanguageShort: String {
        let key = appState.llmTranslateTo
        return PillTranslateLanguages.first(where: { $0.key == key })?.short ?? "—"
    }

    private var currentLanguageDisplayName: String {
        let key = appState.llmTranslateTo
        return PillTranslateLanguages.first(where: { $0.key == key })?.display ?? "No translation"
    }

    private var currentStyleDisplayName: String {
        MacLlmStyles.first(where: { $0.key == appState.llmStyle })?.label ?? appState.llmStyle.capitalized
    }

    // MARK: - Scroll cycling (debounced 250ms, persists via FFI)

    private func cycleLanguage(delta: CGFloat) {
        // Every wheel event, throttled or not, keeps the pill open.
        DispatchQueue.main.async { keepOpenWhileScrolling("lang") }
        guard throttle() else { return }
        let keys = PillTranslateLanguages.map { $0.key }
        precondition(!keys.isEmpty, "PillTranslateLanguages must not be empty")
        let current = keys.firstIndex(of: appState.llmTranslateTo) ?? 0
        let step = delta > 0 ? -1 : 1
        let next = (current + step + keys.count) % keys.count
        let key = keys[next]
        // Defer the AppState mutation + FFI call to the next runloop
        // tick so we don't re-enter a SwiftUI body update from inside
        // an AppKit scrollWheel handler. This is the documented fix
        // for "Modifying state during view update" and matches
        // Apple's recommendation for NSEvent-driven UI updates.
        DispatchQueue.main.async {
            appState.llmTranslateTo = key
            DimmyCore.shared.setConfig(["llm_translate_to": key])
            showTooltip("Translate to: \(currentLanguageDisplayName)")
        }
    }

    private func cycleStyle(delta: CGFloat) {
        // Every wheel event, throttled or not, keeps the pill open.
        DispatchQueue.main.async { keepOpenWhileScrolling("style") }
        guard throttle() else { return }
        let keys = MacLlmStyles.map { $0.key }
        precondition(!keys.isEmpty, "MacLlmStyles must not be empty")
        let current = keys.firstIndex(of: appState.llmStyle) ?? 0
        let step = delta > 0 ? -1 : 1
        let next = (current + step + keys.count) % keys.count
        let key = keys[next]
        DispatchQueue.main.async {
            appState.llmStyle = key
            appState.llmEnabled = key != "off"
            DimmyCore.shared.setConfig([
                "llm_style": key,
                "llm_enabled": key != "off",
            ])
            showTooltip("Style: \(currentStyleDisplayName)")
        }
    }

    private func keepOpenWhileScrolling(_ item: String) {
        hoverExitTask?.cancel()
        hoverExitTask = nil
        isHovering = true
        hoverItem = item
    }

    private func throttle() -> Bool {
        let now = Date()
        if now.timeIntervalSince(lastScrollAt) < 0.25 { return false }
        lastScrollAt = now
        return true
    }

    private func showTooltip(_ text: String) {
        tooltipHideTask?.cancel()
        withAnimation(.easeOut(duration: 0.18)) { scrollTooltip = text }
        tooltipHideTask = Task { @MainActor in
            try? await Task.sleep(nanoseconds: 1_500_000_000)
            if !Task.isCancelled {
                withAnimation(.easeIn(duration: 0.25)) { scrollTooltip = nil }
            }
        }
    }

    // MARK: - Recording State (uses borderStyle from settings)

    /// While recording the pill is a circle with the waveform only; the
    /// pointer on it opens the full capsule (waveform + stop).
    private var recordingCompact: Bool { !isHovering }

    private func recordingView(mode: RecordingMode) -> some View {
        let layout = stackLayout(12)
        return layout {
            // When the pill is mirroring a paused meeting, replace the
            // dictation waveform (which is dictation-only data) with a
            // pause glyph so the user sees at a glance that audio is
            // not being captured. The Stop button on the right still
            // routes through the meeting recap pipeline as before.
            if appState.meetingActive && appState.meetingIsPaused {
                HStack(spacing: 6) {
                    Image(systemName: "pause.circle.fill")
                        .font(.system(size: 13))
                        .foregroundStyle(Color.orange)
                    if !recordingCompact && !isVertical {
                        Text("Meeting paused")
                            .font(.system(size: 11, weight: .medium))
                            .foregroundStyle(Color.orange)
                    }
                }
                .accessibilityLabel("Meeting paused")
            } else {
                // Bars run along the capsule, so on the sides they turn with it.
                if isVertical {
                    WaveformView(levels: appState.waveformLevels, style: activeWaveformStyle,
                                 compact: recordingCompact)
                        .fixedSize()
                        .rotationEffect(.degrees(90))
                        .frame(width: 18, height: recordingCompact ? 20 : 40)
                } else {
                    WaveformView(levels: appState.waveformLevels, style: activeWaveformStyle,
                                 compact: recordingCompact)
                }
            }

            // Win parity: the open capsule shows mm:ss; on the sides the
            // minutes sit above the seconds.
            if !recordingCompact {
                TimelineView(.periodic(from: recordingStart, by: 1)) { ctx in
                    Text(Self.clock(from: recordingStart, to: ctx.date, vertical: isVertical))
                        .font(.system(size: isVertical ? 10 : 11, weight: .semibold))
                        .monospacedDigit()
                        .multilineTextAlignment(.center)
                        .foregroundStyle(Color.primary.opacity(0.93))
                }
            }

            if mode == .toggle && !recordingCompact {
                Button(action: {
                    // Mirror of Win PillWindow.Stop_Click: when a
                    // meeting is in flight, route Stop through the
                    // meeting recap pipeline. Otherwise fall back to
                    // the dictation toggle stop. The dictation path
                    // pastes the transcript; the meeting path runs
                    // the LLM recap and saves recap.md.
                    if appState.meetingActive {
                        PillWindowController.stopMeetingFromPill(appState: appState)
                    } else {
                        HotkeyManager.shared.stopToggleRecording()
                    }
                }) {
                    RoundedRectangle(cornerRadius: 2.5)
                        .fill(Color.primary.opacity(0.9))
                        .frame(width: 11, height: 11)
                }
                .buttonStyle(.plain)
                .contentShape(Rectangle())
            }
        }
        .frame(width: recordingWidth, height: recordingHeight)
        .padding(stackEdge, recordingCompact ? 0 : 14)
        .background(
            Capsule()
                .fill(.ultraThickMaterial)
        )
        .overlay(recordingBorderOverlay)
        .shadow(color: recordingGlowColor(offset: 0.0), radius: 10)
        // The pill lights up when the microphone does: from then on every
        // word is recorded, and the clock counts from there.
        .opacity(appState.micLive ? 1 : 0.45)
        .onChange(of: appState.micLive) { _, live in
            if live { recordingStart = Date() }
        }
        .animation(.easeInOut(duration: 0.18), value: isHovering)
        .onHover(perform: pillHover)
        .onAppear {
            borderPhase = 0
            recordingStart = Date()
            // The rainbow border rotates at a voice-driven speed (see
            // PillRotationDriver); every other style keeps the fixed 2.5 s
            // pulse it has always had. Exactly one of the two runs, so the
            // pill never re-renders off two clocks at once.
            if activeBorderStyle == .rainbow {
                rotation.start()
            } else {
                withAnimation(.linear(duration: 2.5).repeatForever(autoreverses: false)) {
                    borderPhase = 360
                }
            }
        }
        .onDisappear {
            borderPhase = 0
            rotation.stop()
        }
    }

    /// Border overlay that respects the selected border style
    @ViewBuilder
    private var recordingBorderOverlay: some View {
        let style = activeBorderStyle
        switch style {
        case .rainbow:
            Capsule()
                .stroke(rainbowGradient(phase: rotation.angleDeg), lineWidth: 1.5)
        case .none:
            Capsule()
                .stroke(Color.clear, lineWidth: 0)
        default:
            // Solid color with pulsing opacity
            Capsule()
                .stroke(style.solidColor.opacity(0.5 + 0.5 * sin(borderPhase * .pi / 180.0)), lineWidth: 1.5)
        }
    }

    /// Glow color for recording, respecting border style
    private func recordingGlowColor(offset: Double) -> Color {
        let style = activeBorderStyle
        switch style {
        case .rainbow:
            return phaseGlowColor(phase: rotation.angleDeg, offset: offset).opacity(0.4)
        case .none:
            return .clear
        default:
            let pulse = 0.2 + 0.2 * sin(borderPhase * .pi / 180.0 + offset * .pi * 2)
            return style.glowColor.opacity(pulse)
        }
    }

    // MARK: - Transcribing State

    private var transcribingView: some View {
        HStack(spacing: 8) {
            ProgressView()
                .controlSize(.small)
                .scaleEffect(0.7)
                .tint(Self.sky)
            if !isVertical {
                Text("Transcribing...")
                    .font(.system(size: 11, weight: .medium))
                    .foregroundColor(.secondary)
                    .lineLimit(1)
                    .fixedSize()
            }
        }
        .frame(width: isVertical ? pillHeight : nil, height: pillHeight)
        .padding(.horizontal, isVertical ? 0 : 14)
        .background(
            Capsule()
                .fill(.ultraThickMaterial)
        )
        .overlay(
            Capsule()
                .stroke(Self.sky.opacity(0.5), lineWidth: 1.5)
        )
        .shadow(color: Self.sky.opacity(0.3), radius: 8)
    }

    // MARK: - LLM Processing State

    private var processingView: some View {
        HStack(spacing: 8) {
            Image(systemName: "sparkle")
                .font(.system(size: 12, weight: .semibold))
                .foregroundColor(Self.sparkle)
            if !isVertical {
                Text(llmLabel.isEmpty ? "Processing..." : llmLabel)
                    .font(.system(size: 11, weight: .medium))
                    .foregroundColor(.secondary)
                    .lineLimit(1)
                    .truncationMode(.tail)
                    .frame(maxWidth: 160)
                    .fixedSize()
            }
        }
        .frame(width: isVertical ? pillHeight : nil, height: pillHeight)
        .padding(.horizontal, isVertical ? 0 : 14)
        .background(
            Capsule()
                .fill(.ultraThickMaterial)
        )
        .overlay(
            Capsule()
                .stroke(Self.aiPurple.opacity(0.5), lineWidth: 1.5)
        )
        .shadow(color: Self.aiPurple.opacity(0.3), radius: 8)
    }

    // MARK: - Recap State

    /// Whether the pill should say a meeting recap is running. Only when it
    /// is otherwise idle: a dictation started during a recap takes the pill,
    /// and the recap comes back when the dictation ends.
    static func clock(from start: Date, to now: Date, vertical: Bool) -> String {
        let secs = max(0, Int(now.timeIntervalSince(start)))
        return String(format: "%02d", secs / 60) + (vertical ? "\n" : ":") + String(format: "%02d", secs % 60)
    }

    static func showsRecap(state: RecordingState, recapsRunning: Int) -> Bool {
        guard case .idle = state else { return false }
        return recapsRunning > 0
    }

    /// A file transcription (Telegram, a loaded file, Regenerate transcript)
    /// runs while the dictation is idle: shown, but it never holds the
    /// dictation's state, so a press still starts a dictation.
    static func showsBackgroundTranscribe(state: RecordingState, transcribesRunning: Int) -> Bool {
        guard case .idle = state else { return false }
        return transcribesRunning > 0
    }

    /// A meeting recap is running. Its own word and colour: the pill used to
    /// say "Transcribing..." for the whole LLM call when a meeting was stopped
    /// from it, and nothing at all when the recap started from the meeting
    /// window or a regenerate.
    private var recapView: some View {
        HStack(spacing: 8) {
            ProgressView()
                .controlSize(.small)
                .scaleEffect(0.7)
            if !isVertical {
                Text("Recap...")
                    .font(.system(size: 11, weight: .medium))
                    .foregroundColor(.secondary)
                    .lineLimit(1)
                    .fixedSize()
            }
        }
        .frame(width: isVertical ? pillHeight : nil, height: pillHeight)
        .padding(.horizontal, isVertical ? 0 : 14)
        .background(
            Capsule()
                .fill(.ultraThickMaterial)
        )
        .overlay(
            Capsule()
                .stroke(Color.teal.opacity(0.4), lineWidth: 1.5)
        )
        .shadow(color: .teal.opacity(0.3), radius: 8)
    }

    // MARK: - Error State

    /// Win parity: the pill's ErrorPanel (red badge + the message). Standing
    /// vertical there is no room for text: the badge alone, message on hover.
    private func errorView(_ message: String) -> some View {
        HStack(spacing: 6) {
            Image(systemName: "exclamationmark.circle.fill")
                .font(.system(size: 12, weight: .semibold))
                .foregroundColor(Self.errorRed)
            if !isVertical {
                Text(message)
                    .font(.system(size: 11, weight: .medium))
                    .foregroundColor(Self.errorRed)
                    .lineLimit(1)
                    .truncationMode(.tail)
                    .frame(maxWidth: 160)
                    .fixedSize()
            }
        }
        .frame(width: isVertical ? pillHeight : nil, height: pillHeight)
        .padding(.horizontal, isVertical ? 0 : 14)
        .background(
            Capsule()
                .fill(.ultraThickMaterial)
        )
        .overlay(
            Capsule()
                .stroke(Self.errorRed.opacity(0.5), lineWidth: 1.5)
        )
        .shadow(color: Self.errorRed.opacity(0.3), radius: 8)
        .help(message)
    }

    // MARK: - Completion State

    private var completionView: some View {
        Image(systemName: "checkmark")
            .font(.system(size: 13, weight: .bold))
            .foregroundColor(Self.readyGreen)
            .scaleEffect(showCheckmark ? 1.0 : 0.3)
            .opacity(showCheckmark ? 1.0 : 0.0)
            // A circle the size of the idle one (it used to be a wider capsule).
            .frame(width: pillHeight, height: pillHeight)
            .background(
                Capsule()
                    .fill(.ultraThickMaterial)
            )
            .overlay(
                Capsule()
                    .stroke(Self.readyGreen.opacity(0.5), lineWidth: 1.5)
            )
            .shadow(color: Self.readyGreen.opacity(0.15), radius: 8)
            .onAppear {
                withAnimation(.spring(response: 0.25, dampingFraction: 0.6)) {
                    showCheckmark = true
                }
            }
            .onDisappear {
                showCheckmark = false
            }
    }

    // MARK: - Rainbow gradient helpers

    private func rainbowGradient(phase: Double) -> AngularGradient {
        AngularGradient(
            gradient: Gradient(colors: rainbowColors),
            center: .center,
            angle: .degrees(phase)
        )
    }

    /// Phase-based rotating glow (used for rainbow style)
    private func phaseGlowColor(phase: Double, offset: Double) -> Color {
        let hue = ((phase / 360.0) + offset).truncatingRemainder(dividingBy: 1.0)
        return Color(hue: hue, saturation: 0.6, brightness: 1.0).opacity(0.4)
    }

    private static func warningText(for status: HotkeyStatus) -> String {
        switch status {
        case .installed, .uninstalled: return ""
        case .accessibilityMissing: return "Shortcut disabled: grant Accessibility in System Settings"
        case .tapFailed(let reason): return "Shortcut disabled: \(reason)"
        }
    }

    private var rainbowColors: [Color] {
        // Four clean bands, the first repeated to close the loop (no seam).
        [
            Color(red: 0x42 / 255.0, green: 0x85 / 255.0, blue: 0xF4 / 255.0),
            Color(red: 0xEA / 255.0, green: 0x43 / 255.0, blue: 0x35 / 255.0),
            Color(red: 0xFB / 255.0, green: 0xBC / 255.0, blue: 0x05 / 255.0),
            Color(red: 0x34 / 255.0, green: 0xA8 / 255.0, blue: 0x53 / 255.0),
            Color(red: 0x42 / 255.0, green: 0x85 / 255.0, blue: 0xF4 / 255.0),
        ]
    }
}

extension RecordingState {
    var animationId: Int {
        switch self {
        case .idle: return 0
        case .recording(.pushToTalk): return 1
        case .recording(.toggle): return 2
        case .transcribing: return 3
        case .processing: return 4
        case .completing: return 5
        case .error: return 6
        }
    }
}
// MARK: - PillRotationDriver

/// Drives the rainbow border's rotation while recording. Mirror of the Win
/// `PillWindow.StartRainbowAnimation`: the gradient idles during a pause and
/// spins up while the user speaks.
///
/// Two details are load-bearing and easy to get wrong:
///  - the phase is ACCUMULATED, never derived from elapsed x speed, or it
///    jumps the moment the speed changes;
///  - the input is the RAW amplitude, not the boosted level the waveform
///    bars use, because that one is relative and would read a quiet room's
///    background noise as speech.
@MainActor
final class PillRotationDriver: ObservableObject {
    @Published private(set) var angleDeg: Double = 0

    private static let slowDegPerSec = 40.0
    private static let fastDegPerSec = 220.0
    /// Absolute thresholds on the raw amplitude, same values as the Win pill.
    private static let voiceFloor = 0.02
    private static let voiceCeil = 0.12

    private var timer: Timer?
    private var speedDeg = PillRotationDriver.slowDegPerSec
    private var lastTick = Date()

    func start() {
        timer?.invalidate()
        angleDeg = 0
        speedDeg = Self.slowDegPerSec
        lastTick = Date()
        timer = Timer.scheduledTimer(withTimeInterval: 1.0 / 30.0, repeats: true) { [weak self] _ in
            Task { @MainActor in self?.tick() }
        }
    }

    func stop() {
        timer?.invalidate()
        timer = nil
    }

    private func tick() {
        let now = Date()
        // Clamped: a stalled main thread must not teleport the gradient.
        let dt = min(max(now.timeIntervalSince(lastTick), 0), 0.1)
        lastTick = now

        // Always-mix, like the Win pill: react to mic OR system audio.
        let mic = DimmyCore.shared.getAmplitude()
        let sys = DimmyCore.shared.getLoopbackAmplitude()
        let amp = Double(max(mic.isFinite ? mic : 0, sys.isFinite ? sys : 0))

        let voice = min(max((amp - Self.voiceFloor) / (Self.voiceCeil - Self.voiceFloor), 0), 1)
        let target = Self.slowDegPerSec + (Self.fastDegPerSec - Self.slowDegPerSec) * voice
        // Ease toward the target (~200 ms) so the speed glides instead of
        // snapping on every sample.
        speedDeg += (target - speedDeg) * 0.15
        angleDeg = (angleDeg + speedDeg * dt).truncatingRemainder(dividingBy: 360)
    }
}
