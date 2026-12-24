import SwiftUI

/// Settings → Integrations page. Mac mirror of the Win
/// `IntegrationsPanel`, summary card + 3-step sheet wizard
/// (`NotionConnectSheet`) for full setup. Re-runnable: "Change
/// destination" reopens the wizard at step 3.
struct MacIntegrationsPage: View {
    @ObservedObject var appState: AppState

    @State private var showWizard: Bool = false
    @State private var wizardInitialStep: Int = 1
    @State private var statusMessage: String = ""
    @State private var statusIsError: Bool = false
    @State private var showDisconnectConfirm: Bool = false
    @State private var showClaudeWizard: Bool = false
    @State private var forceClaudeWizardAtStep1: Bool = false
    @State private var showGeminiWizard: Bool = false
    @State private var showCodexWizard: Bool = false
    @State private var forceCodexWizardAtStep1: Bool = false
    @State private var showKimiWizard: Bool = false
    @State private var forceKimiWizardAtStep1: Bool = false
    @State private var showKimiDesktopWizard: Bool = false
    @State private var kimiDesktopStep: Int = 1
    @State private var showMcpWizard: Bool = false
    @State private var mcpStatus: DimmyCore.ClaudeDesktopStatus = .empty
    @State private var mcpRefreshTimer: Timer? = nil
    @State private var showMcpDisconnectConfirm: Bool = false
    @State private var claudeIconPath: String? = nil
    @State private var showConfluenceSheet: Bool = false
    @State private var calendarStatusText: String = "Off"
    @State private var calendarNeedsSetup: Bool = false
    @State private var confluenceSheetStep: Int = 1
    @State private var confluenceConnected: Bool = false
    @State private var showTelegramSheet: Bool = false
    @State private var showTelegramLogoutConfirm: Bool = false

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            MacGroupLabel(text: "Anthropic, Claude Code subscription")
            // Detailed status + sign-in card. Sign-in opens the
            // browser via `claude /login` running in Terminal, the
            // token is stored either in `~/.claude/credentials.json`
            // or (recent CLIs) macOS Keychain under service
            // "Claude Code-credentials". Dimmy never touches the
            // token directly; only probes existence.
            MacClaudeCodeCard(
                appState: appState,
                onWizardRequested: {
                    forceClaudeWizardAtStep1 = true
                    showClaudeWizard = true
                }
            )
            MacGroupFooter(text: "OAuth token stays with the `claude` CLI in macOS Keychain (or ~/.claude/credentials.json). Dimmy only checks existence, never reads the token.")

            Spacer().frame(height: 24)
            MacGroupLabel(text: "OpenAI subscription")
            // Use the user's ChatGPT plan via the local `codex` CLI —
            // mirror of the Claude Code card above. Dimmy never reads
            // ~/.codex/auth.json; the CLI owns the token.
            MacCodexCard(
                appState: appState,
                onWizardRequested: {
                    forceCodexWizardAtStep1 = true
                    showCodexWizard = true
                }
            )
            MacGroupFooter(text: "Uses your ChatGPT plan through the `codex` CLI, no API key spent. The OAuth token stays with Codex in ~/.codex. Dimmy only checks that you're signed in.")

            Spacer().frame(height: 24)
            MacGroupLabel(text: "Google (Gemini CLI)")
            // Gated off by default: Google ended Gemini CLI access for
            // personal accounts on 2026-06-18, so only Code Assist work
            // seats can use it. See MacGeminiCliCard for why that is a gate
            // rather than a preference.
            MacGeminiCliCard(
                appState: appState,
                onWizardRequested: { showGeminiWizard = true }
            )
            MacGroupFooter(text: "Runs the `gemini` CLI locally with the login it stored. Dimmy never reads your credentials.")

            Spacer().frame(height: 24)
            MacGroupLabel(text: "Kimi (Kimi Code)")
            // The user's Kimi membership through the local `kimi` CLI,
            // driven over ACP. Turn it on per output in Settings → Output.
            MacKimiCliCard(
                appState: appState,
                onWizardRequested: {
                    forceKimiWizardAtStep1 = true
                    showKimiWizard = true
                }
            )
            MacGroupFooter(text: "Uses your Kimi plan through the `kimi` CLI, no API key spent. The token stays with Kimi Code in ~/.kimi-code. Dimmy only checks that you're signed in.")

            Spacer().frame(height: 12)
            // Kimi Work (the Kimi app) reads Dimmy's meetings through a personal
            // plugin; Connect also covers Kimi Code via ~/.kimi-code/mcp.json. The Kimi
            // sibling of the Claude Desktop card. Wizard: install, connect, verify.
            MacKimiDesktopCard(onWizardRequested: { step in
                kimiDesktopStep = step
                showKimiDesktopWizard = true
            })
            .id(showKimiDesktopWizard) // re-probe after the sheet closes

            Spacer().frame(height: 24)
            MacGroupLabel(text: "Calendar")

            // The one integration Dimmy cannot connect for you. Notion and
            // Confluence take a token you paste; this borrows the OAuth
            // already inside your `claude` CLI, and that handshake only
            // happens in an interactive session. Verified 2026-09-23:
            // authorising on claude.ai left the CLI reporting zero
            // connector tools; only /mcp locally fixed it. So the card
            // reports the real state and opens the session where it can be
            // fixed, and never pretends to own the handshake.
            MacTile {
                MacRow(
                    "Outlook or Google Calendar",
                    description: "Links each meeting to its appointment, through the calendar connector in your Claude subscription.",
                    hint: "When a meeting starts, Dimmy asks which appointment it is and offers to link it, so the recap can name who was invited. It uses the calendar connector in your own Claude subscription, so there is no separate login to Dimmy. Your appointments for that day are read through it.",
                    icon: "calendar",
                    iconBackground: Color(red: 0.0, green: 0.47, blue: 0.83)
                ) {
                    Toggle("", isOn: Binding(
                        get: { appState.calendarContextEnabled },
                        set: { newValue in
                            appState.calendarContextEnabled = newValue
                            DimmyCore.shared.setConfig(appState.toRustConfig())
                            if newValue { refreshCalendarStatus() }
                            else { calendarStatusText = "Off" }
                        }
                    ))
                    .labelsHidden()
                    .toggleStyle(.switch)
                }
                MacRow(calendarStatusText, showsDivider: false) {
                    HStack(spacing: 8) {
                        if calendarNeedsSetup {
                            Button("Connect the calendar") {
                                let ok = DimmyCore.shared.calendarSpawnSetup()
                                calendarStatusText = ok
                                    // Naming the command matters: if the
                                    // session does not open on the connector
                                    // list, this sentence is the difference
                                    // between a working feature and a dead
                                    // button.
                                    ? "A Claude window is open. Type /mcp, pick your calendar, then Check again."
                                    : "Could not open Claude. Is the CLI installed?"
                            }
                        }
                        Button("Check again") { refreshCalendarStatus() }
                            .disabled(!appState.calendarContextEnabled)
                    }
                }
            }

            Spacer().frame(height: 24)
            MacGroupLabel(text: "Notion")

            // Summary card, current state + action buttons.
            summaryCard

            // Auto-send toggle, only meaningful once connected.
            // Stays inline (not in wizard) because users may flip it
            // on/off over time without re-entering setup.
            Spacer().frame(height: 16)
            MacGroupLabel(text: "Automation")
            MacTile {
                MacRow(
                    "Auto-send each meeting",
                    hint: "When on, every meeting's recap uploads to your Notion destination as soon as the recap finishes. When off, you click Send to Notion from the meeting Done view per meeting.",
                    showsDivider: false
                ) {
                    Toggle("", isOn: Binding(
                        get: { appState.notionAutoSend },
                        set: { newValue in
                            appState.notionAutoSend = newValue
                            DimmyCore.shared.setConfig(appState.toRustConfig())
                        }
                    ))
                    .labelsHidden()
                    .toggleStyle(.switch)
                    .disabled(!appState.hasNotionToken)
                }
            }

            // Status message bar
            if !statusMessage.isEmpty {
                Spacer().frame(height: 16)
                MacNote(
                    title: statusIsError ? "There was a problem" : "Notion",
                    message: statusMessage,
                    systemImage: statusIsError ? "exclamationmark.triangle.fill" : "checkmark.circle.fill"
                )
            }

            // Help footer
            Spacer().frame(height: 16)
            HStack(spacing: 4) {
                Text("Free Notion accounts work. Token + destination stay on this Mac.")
                    .font(.system(size: 11))
                    .foregroundStyle(.secondary)
                MacInfoButton(text: "Free Notion plans have no per-plan API limits, only the standard 3 requests/sec rate limit. Token + destination are stored locally; only the recap markdown leaves this Mac when you (or auto-send) trigger an upload.")
            }
            .fixedSize(horizontal: false, vertical: true)

            // Confluence: the corporate sibling of Notion, kept a separate
            // section rather than a destination dropdown on the Notion card.
            // The two are not alternatives — a personal Notion and a team wiki
            // can both be on, and someone moving between them wants to see the
            // old one still connected while trying the new one.
            Spacer().frame(height: 24)
            MacGroupLabel(text: "Confluence")
            confluenceCard

            Spacer().frame(height: 16)
            MacGroupLabel(text: "Automation")
            MacTile {
                MacRow(
                    "Auto-send each meeting",
                    hint: "On publishes each recap to the company wiki as soon as it is ready. Off lets you send manually from the meeting Done view.",
                    showsDivider: false
                ) {
                    Toggle("", isOn: Binding(
                        get: { appState.confluenceAutoSend },
                        set: { newValue in
                            appState.confluenceAutoSend = newValue
                            DimmyCore.shared.setConfig(appState.toRustConfig())
                        }
                    ))
                    .labelsHidden()
                    .toggleStyle(.switch)
                    .disabled(!confluenceConnected)
                }
            }

            Spacer().frame(height: 24)
            MacGroupLabel(
                text: "Telegram",
                info: """
                1. Connect your own Telegram account below, with the QR code or your phone number.
                2. On your phone, record a voice message or pick any audio file.
                3. Send it to Saved Messages, your chat with yourself. Inside Telegram: touch and hold the audio, Forward, Saved Messages. From another app: Share, Telegram, Saved Messages.
                4. Dimmy on this Mac picks it up, transcribes it and writes the recap.

                Dimmy is an unofficial app that uses the Telegram API. It signs in as you and reads only the audio in Saved Messages. It never touches your other chats, and the login stays on this Mac.
                """)
            telegramCard

            // Auto-process toggle: skip the nudge and process every
            // shared audio on its own. Only meaningful once connected.
            Spacer().frame(height: 16)
            MacGroupLabel(text: "Automation")
            MacTile {
                MacRow(
                    "Transcribe and recap automatically",
                    hint: "When on, every audio you forward to Saved Messages is transcribed and recapped on its own. When off, Dimmy asks first with a small prompt.",
                    showsDivider: false
                ) {
                    Toggle("", isOn: Binding(
                        get: { appState.telegramAutoProcess },
                        set: { newValue in
                            appState.telegramAutoProcess = newValue
                            DimmyCore.shared.setConfig(appState.toRustConfig())
                            TelegramService.shared.setAutoProcess(newValue)
                        }
                    ))
                    .labelsHidden()
                    .toggleStyle(.switch)
                    .disabled(appState.telegramPhase != "connected")
                }
            }

            if let err = appState.telegramError, !err.isEmpty {
                Spacer().frame(height: 16)
                MacNote(
                    title: "Telegram",
                    message: err,
                    systemImage: "exclamationmark.triangle.fill")
            }

            Spacer().frame(height: 16)
            MacGroupFooter(text: "Record on your phone, forward the audio to your own Saved Messages, and Dimmy transcribes + recaps it here.")

            Spacer().frame(height: 24)
            MacGroupLabel(text: "Claude Desktop (MCP)")
            mcpCard
            MacGroupFooter(text: "Claude Desktop spawns Dimmy's MCP binary locally, no network round-trip. Disconnect removes the entry from claude_desktop_config.json.")
        }
        .sheet(isPresented: $showWizard) {
            NotionConnectSheet(
                appState: appState,
                initialStep: wizardInitialStep,
                onClose: {
                    showWizard = false
                    if appState.hasNotionToken && !appState.notionTargetTitle.isEmpty {
                        statusIsError = false
                        statusMessage = "Recaps will land in '\(appState.notionTargetTitle)'."
                    }
                }
            )
        }
        .sheet(isPresented: $showClaudeWizard) {
            ClaudeConnectSheet(
                appState: appState,
                onClose: {
                    showClaudeWizard = false
                    forceClaudeWizardAtStep1 = false
                    DimmyCore.shared.recheckClaudeCode()
                    appState.refreshClaudeCodeStatus()
                },
                onComplete: { ok in
                    if ok {
                        // Flip llm_auth_method=subscription so the user
                        // sees the integration go live without a
                        // second click in Output → LLM. Mirror of the
                        // Win wizard completion path.
                        appState.llmAuthMethod = "subscription"
                        DimmyCore.shared.setConfig(appState.toRustConfig())
                        DimmyCore.shared.trackEvent("claude_code.wizard_completed")
                    }
                },
                forceStartAtStep1: forceClaudeWizardAtStep1
            )
        }
        .sheet(isPresented: $showGeminiWizard) {
            GeminiConnectSheet(
                appState: appState,
                onClose: {
                    showGeminiWizard = false
                    _ = DimmyCore.shared.recheckGeminiCli()
                },
                onComplete: { ok in
                    if ok {
                        // Real endpoint + subscription auth, the shape macOS
                        // settled on in June. A synthetic URL would be
                        // migrated away on the next load and make the model
                        // picker jump.
                        appState.llmApiUrl =
                            "https://generativelanguage.googleapis.com/v1beta/models"
                        appState.llmAuthMethod = "subscription"
                        DimmyCore.shared.setConfig(appState.toRustConfig())
                        DimmyCore.shared.trackEvent("gemini_cli.wizard_completed")
                    }
                    showGeminiWizard = false
                }
            )
        }
        .sheet(isPresented: $showKimiDesktopWizard) {
            KimiDesktopConnectSheet(
                onClose: { showKimiDesktopWizard = false },
                initialStep: kimiDesktopStep
            )
        }
        .sheet(isPresented: $showKimiWizard) {
            KimiConnectSheet(
                appState: appState,
                onClose: {
                    showKimiWizard = false
                    forceKimiWizardAtStep1 = false
                    _ = DimmyCore.shared.recheckKimi()
                    appState.refreshKimiStatus()
                },
                onComplete: { _ in appState.refreshKimiStatus() },
                forceStartAtStep1: forceKimiWizardAtStep1
            )
        }
        .sheet(isPresented: $showCodexWizard) {
            CodexConnectSheet(
                appState: appState,
                onClose: {
                    showCodexWizard = false
                    forceCodexWizardAtStep1 = false
                    _ = DimmyCore.shared.recheckCodex()
                },
                onComplete: { ok in
                    if ok {
                        // "Close & enable" — point the LLM (rewrite + the
                        // recap that follows it) at codex://default so the
                        // integration goes live without a second click.
                        // Mirror of the card toggle; reversible there.
                        appState.llmApiUrl = "codex://default"
                        DimmyCore.shared.setConfig(appState.toRustConfig())
                        DimmyCore.shared.trackEvent("codex.wizard_completed")
                    }
                },
                forceStartAtStep1: forceCodexWizardAtStep1
            )
        }
        .confirmationDialog(
            "Disconnect Notion?",
            isPresented: $showDisconnectConfirm,
            titleVisibility: .visible
        ) {
            Button("Disconnect", role: .destructive) { disconnect() }
            Button("Cancel", role: .cancel) { }
        } message: {
            Text("Dimmy will forget your token and destination. Your Notion content stays untouched.")
        }
        .sheet(isPresented: $showMcpWizard) {
            ClaudeDesktopConnectSheet(
                appState: appState,
                onClose: {
                    showMcpWizard = false
                    refreshMcpStatus()
                },
                onComplete: { _ in refreshMcpStatus() }
            )
        }
        .confirmationDialog(
            "Disconnect Claude Desktop?",
            isPresented: $showMcpDisconnectConfirm,
            titleVisibility: .visible
        ) {
            Button("Disconnect", role: .destructive) {
                _ = DimmyCore.shared.uninstallClaudeDesktopExtension()
                refreshMcpStatus()
            }
            Button("Cancel", role: .cancel) { }
        } message: {
            Text("Dimmy will remove its entry from Claude Desktop's MCP config. Your other MCP servers stay in place. Restart Claude Desktop afterwards so it forgets the connection.")
        }
        .sheet(isPresented: $showTelegramSheet) {
            TelegramConnectSheet(
                appState: appState,
                onClose: {
                    showTelegramSheet = false
                    TelegramService.shared.refreshState(appState: appState)
                }
            )
        }
        .confirmationDialog(
            "Log out of Telegram?",
            isPresented: $showTelegramLogoutConfirm,
            titleVisibility: .visible
        ) {
            Button("Log out", role: .destructive) {
                _ = DimmyCore.shared.telegramLogout()
            }
            Button("Cancel", role: .cancel) { }
        } message: {
            Text("Dimmy will sign out of your Telegram account on this Mac. Your messages stay untouched.")
        }
        .onAppear {
            appState.refreshClaudeCodeStatus()
            refreshMcpStatus()
            // The status row used to read "Off" on open even with the
            // feature on, until "Check again". Windows checks on Loaded.
            if appState.calendarContextEnabled { refreshCalendarStatus() }
            TelegramService.shared.refreshState(appState: appState)
            Task { claudeIconPath = await ClaudeIconExtractor.tryExtract() }
        }
        .onDisappear {
            mcpRefreshTimer?.invalidate()
            mcpRefreshTimer = nil
        }
    }

    // MARK: - Summary card

    @ViewBuilder
    private var summaryCard: some View {
        HStack(alignment: .top, spacing: 14) {
            // Real Notion logo, bundled SVG (Providers/notion.imageset).
            // Rendered as a template so the monochrome mark tints to the
            // label colour: black in light, white in dark (the asset itself
            // is the black "original" mark, invisible on a dark surface).
            Image("notion")
                .renderingMode(.template)
                .resizable()
                .scaledToFit()
                .foregroundStyle(.primary)
                .frame(width: 40, height: 40)

            VStack(alignment: .leading, spacing: 6) {
                Text("Notion").font(.system(size: 16, weight: .semibold))
                Text(headerStatusText)
                    .font(.system(size: 13))
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)

                HStack(spacing: 8) {
                    if appState.hasNotionToken {
                        Button("Change destination") {
                            wizardInitialStep = 3
                            showWizard = true
                        }
                        Button("Re-run wizard") {
                            wizardInitialStep = 1
                            showWizard = true
                        }
                        .help("Walk through the connect + destination steps again from scratch")
                        Button("Disconnect") { showDisconnectConfirm = true }
                    } else {
                        Button("Connect Notion") {
                            wizardInitialStep = 1
                            showWizard = true
                        }
                        .buttonStyle(.borderedProminent)
                    }
                }
                .padding(.top, 4)
            }
            Spacer()
            Image(systemName: appState.hasNotionToken ? "checkmark.circle.fill" : "circle")
                .font(.system(size: 22))
                .foregroundStyle(appState.hasNotionToken ? .green : .secondary)
        }
        .padding(16)
        .background(
            RoundedRectangle(cornerRadius: 8)
                .fill(Color(NSColor.controlBackgroundColor))
        )
        .overlay(
            RoundedRectangle(cornerRadius: 8)
                .stroke(Color.gray.opacity(0.25), lineWidth: 1)
        )
    }

    private var headerStatusText: String {
        if appState.hasNotionToken {
            if !appState.notionTargetTitle.isEmpty {
                return "Connected. Recaps land in '\(appState.notionTargetTitle)'."
            }
            return "Connected · pick a destination"
        }
        return "Not connected"
    }

    // MARK: - Telegram card

    @ViewBuilder
    // ── Confluence ──────────────────────────────────────────────────

    /// Mirrors the Windows card: mark, one line of state, and the actions.
    ///
    /// Three states, not two. A token with no space chosen is connected but
    /// NOT ready, and saying just "connected" there would promise that sending
    /// works when the first recap would fail.
    private var confluenceCard: some View {
        MacTile {
            MacRow(
                "Confluence",
                description: confluenceStateText,
                icon: "network",
                iconBackground: Color(red: 0.02, green: 0.32, blue: 0.80),
                showsDivider: false
            ) {
                HStack(spacing: 8) {
                    if confluenceConnected {
                        Button("Change space") { presentConfluenceSheet(step: 2) }
                        Button("Re-run setup") { presentConfluenceSheet(step: 1) }
                        Button("Disconnect") { disconnectConfluence() }
                    } else {
                        Button("Set up wizard") { presentConfluenceSheet(step: 1) }
                            .buttonStyle(.borderedProminent)
                    }
                }
            }
        }
        .sheet(isPresented: $showConfluenceSheet) {
            ConfluenceConnectSheet(appState: appState,
                                   initialStep: confluenceSheetStep) { completed in
                showConfluenceSheet = false
                if completed { refreshConfluence() }
            }
        }
        .onAppear { refreshConfluence() }
    }

    private var confluenceStateText: String {
        guard confluenceConnected else { return "Not connected." }
        let space = appState.confluenceSpaceName
        let site = appState.confluenceSite
        return space.isEmpty
            ? "Connected to \(site). Pick a space to start sending."
            : "Recaps land in \(space) on \(site)."
    }

    private func presentConfluenceSheet(step: Int) {
        confluenceSheetStep = step
        showConfluenceSheet = true
    }

    private func refreshConfluence() {
        confluenceConnected = DimmyCore.shared.confluenceHasToken
        if let cfg = DimmyCore.shared.getConfig() {
            appState.loadFromRustConfig(cfg)
        }
    }

    private func disconnectConfluence() {
        // Empty token clears it in the keystore; the rest goes through the
        // config round-trip so the core stays the only writer.
        DimmyCore.shared.confluenceSetToken("")
        appState.confluenceSite = ""
        appState.confluenceEmail = ""
        appState.confluenceSpaceId = ""
        appState.confluenceSpaceKey = ""
        appState.confluenceSpaceName = ""
        appState.confluenceAutoSend = false
        DimmyCore.shared.setConfig(appState.toRustConfig())
        refreshConfluence()
    }

    private var telegramCard: some View {
        HStack(alignment: .top, spacing: 14) {
            Image(systemName: "paperplane.circle.fill")
                .font(.system(size: 34))
                .foregroundStyle(Color(red: 0.16, green: 0.63, blue: 0.86))
                .frame(width: 40, height: 40)

            VStack(alignment: .leading, spacing: 6) {
                Text("Telegram").font(.system(size: 16, weight: .semibold))
                Text(telegramHeaderText)
                    .font(.system(size: 13))
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)

                HStack(spacing: 8) {
                    switch appState.telegramPhase {
                    case "connected":
                        Button("Log out") { showTelegramLogoutConfirm = true }
                    case "no_credentials":
                        EmptyView()
                    default:
                        Button("Connect Telegram") { showTelegramSheet = true }
                            .buttonStyle(.borderedProminent)
                    }
                }
                .padding(.top, 4)
            }
            Spacer()
            Image(systemName: appState.telegramPhase == "connected" ? "checkmark.circle.fill" : "circle")
                .font(.system(size: 22))
                .foregroundStyle(appState.telegramPhase == "connected" ? .green : .secondary)
        }
        .padding(16)
        .background(RoundedRectangle(cornerRadius: 8).fill(Color(NSColor.controlBackgroundColor)))
        .overlay(RoundedRectangle(cornerRadius: 8).stroke(Color.gray.opacity(0.25), lineWidth: 1))
    }

    private var telegramHeaderText: String {
        switch appState.telegramPhase {
        case "connected":
            let who = appState.telegramAccount.isEmpty
                ? "Connected"
                : "Connected as \(appState.telegramAccount)"
            return appState.telegramPending > 0
                ? "\(who) · \(appState.telegramPending) waiting"
                : who
        case "no_credentials":
            return "This build has no Telegram API key."
        case "wait_code", "wait_qr", "wait_password":
            return "Finishing sign-in…"
        default:
            return "Not connected. Log in to forward audio from your phone."
        }
    }

    // MARK: - Actions

    private func disconnect() {
        // Empty token = clear in keystore (notion.rs handles the
        // empty-string branch as "forget").
        _ = DimmyCore.shared.notionSetToken("")
        appState.hasNotionToken = false
        appState.notionTargetId = ""
        appState.notionTargetKind = ""
        appState.notionTargetTitle = ""
        appState.notionAutoSend = false
        // includeNotion: true, explicit clear intent. Generic
        // saves omit the target fields to avoid wiping a valid
        // destination accidentally; the disconnect path is one of
        // the only two sites that owns the clear semantics.
        DimmyCore.shared.setConfig(appState.toRustConfig(includeNotion: true))
        statusIsError = false
        statusMessage = "Disconnected. Token and destination removed from this device."
    }

    // MARK: - Claude Desktop MCP card

    private var mcpIsAlive: Bool {
        guard let age = mcpStatus.heartbeatAgeSecs else { return false }
        return age < 90
    }

    @ViewBuilder
    private var mcpCard: some View {
        HStack(alignment: .top, spacing: 14) {
            // Real Claude.app icon when extractable from /Applications;
            // otherwise the real Claude asterisk mark (ClaudeMark.imageset,
            // #D97757 burst), never an invented placeholder.
            // Cached under <configDir>/cache/claude-desktop-icon.png.
            if let p = claudeIconPath, let img = NSImage(contentsOfFile: p) {
                Image(nsImage: img)
                    .resizable()
                    .scaledToFit()
                    .frame(width: 40, height: 40)
            } else {
                Image("ClaudeMark")
                    .resizable()
                    .scaledToFit()
                    .frame(width: 36, height: 36)
                    .frame(width: 40, height: 40)
            }

            VStack(alignment: .leading, spacing: 6) {
                Text("Claude Desktop").font(.system(size: 16, weight: .semibold))
                Text(mcpHeaderText)
                    .font(.system(size: 13))
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)

                HStack(spacing: 8) {
                    if mcpStatus.extensionInstalled {
                        Button("Re-run wizard") { showMcpWizard = true }
                        Button("Disconnect") { showMcpDisconnectConfirm = true }
                        Button("Refresh") { refreshMcpStatus() }
                    } else {
                        Button("Connect Claude Desktop") { showMcpWizard = true }
                            .buttonStyle(.borderedProminent)
                    }
                }
                .padding(.top, 4)
            }
            Spacer()
            Image(systemName: mcpStatusIcon)
                .font(.system(size: 22))
                .foregroundStyle(mcpStatusColor)
        }
        .padding(16)
        .background(RoundedRectangle(cornerRadius: 8).fill(Color(NSColor.controlBackgroundColor)))
        .overlay(RoundedRectangle(cornerRadius: 8).stroke(Color.gray.opacity(0.25), lineWidth: 1))
    }

    private var mcpHeaderText: String {
        if mcpIsAlive {
            if let tool = mcpStatus.lastCallTool {
                return "Connected · last call \(mcpStatus.lastCallAgoSecs ?? 0)s ago (\(tool))"
            }
            return "Connected · heartbeat \(mcpStatus.heartbeatAgeSecs ?? 0)s ago"
        }
        if mcpStatus.extensionInstalled {
            // Heartbeat ages out fast (Claude kills idle MCP servers
            // by design). Keep the wording neutral, not an error.
            if let v = mcpStatus.extensionVersion {
                return "Installed (v\(v)) · Claude spawns on demand"
            }
            return "Installed · Claude spawns on demand"
        }
        return mcpStatus.installed
            ? "Not connected to Claude Desktop yet"
            : "Claude Desktop isn't installed on this Mac"
    }

    private var mcpStatusIcon: String {
        if mcpIsAlive { return "checkmark.circle.fill" }
        if mcpStatus.extensionInstalled { return "checkmark.circle.fill" }
        return "circle"
    }

    private var mcpStatusColor: Color {
        if mcpIsAlive { return .green }
        if mcpStatus.extensionInstalled { return .green }
        return .secondary
    }

    private func refreshMcpStatus() {
        mcpStatus = DimmyCore.shared.claudeDesktopStatus()
    }

    /// Ask the core whether the calendar connector is usable.
    ///
    /// Off the main thread without exception: the probe spawns a CLI turn
    /// and takes seconds. Mirror of Win
    /// SettingsWindow.Calendar.cs::RefreshCalendarStatusAsync.
    private func refreshCalendarStatus() {
        calendarStatusText = "Checking..."
        DispatchQueue.global(qos: .userInitiated).async {
            let raw = DimmyCore.shared.calendarStatus()
            let status: CalendarConnectorStatus? = raw
                .flatMap { $0.data(using: .utf8) }
                .flatMap { try? JSONDecoder().decode(CalendarConnectorStatus.self, from: $0) }

            DispatchQueue.main.async {
                if status?.available == true {
                    // Name what is linked: "Connected" alone left users
                    // guessing whether it was Outlook, Google or nothing.
                    let names = status?.providers ?? []
                    calendarStatusText = names.isEmpty
                        ? "Connected"
                        : "Connected: " + names.joined(separator: " and ")
                    calendarNeedsSetup = false
                    return
                }
                // Each cause gets its own sentence because each has a
                // different fix; "not available" would send the user after
                // the wrong one.
                switch status?.reason ?? "probe_failed" {
                case "disabled":
                    calendarStatusText = "Off"
                    calendarNeedsSetup = false
                case "cli_missing":
                    calendarStatusText = "Needs the Claude Code CLI, which is not installed."
                    calendarNeedsSetup = false
                case "not_logged_in":
                    calendarStatusText = "Sign in to your Claude subscription first, under Output."
                    calendarNeedsSetup = false
                case "rate_limit":
                    calendarStatusText = "Your Claude plan's usage limit is reached. The calendar works again when it resets."
                    calendarNeedsSetup = false
                case "connector_not_authorised":
                    calendarStatusText = "Almost there: the calendar connector still has to be authorised."
                    calendarNeedsSetup = true
                default:
                    calendarStatusText = "Could not check right now."
                    calendarNeedsSetup = true
                }
            }
        }
    }
}
