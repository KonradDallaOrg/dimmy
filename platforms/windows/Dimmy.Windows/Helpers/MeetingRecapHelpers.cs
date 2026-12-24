using System;
using System.Collections.Generic;
using System.Linq;

namespace Dimmy.Windows.Helpers;

/// <summary>
/// Pure helpers behind the meeting-recap pipeline. Extracted out of
/// <see cref="Dimmy.Windows.Views.MeetingWindow"/> so they're unit-
/// testable without spinning up a XAML host.
///
/// Three concerns:
/// <list type="bullet">
/// <item><see cref="BuildStructuredRecapPrompt"/> — assembles the
///   Notion-quality prompt sent to the LLM. The 11 section markers
///   (CONTEXT, TLDR, HIGHLIGHTS, NARRATIVE, KEY_DECISIONS, TOPICS,
///   ACTIONS, OPEN_QUESTIONS, RISKS, NEXT_STEPS, FOLLOWUPS) are the
///   contract between the prompt and <see cref="ParseStructuredRecap"/>.</item>
/// <item><see cref="ParseStructuredRecap"/> — splits the LLM response
///   into a section dictionary on the `===NAME===` markers. Tolerant
///   of missing / out-of-order sections; falls through to a single
///   TLDR entry if no markers are present.</item>
/// <item><see cref="BuildMarkdownFromSections"/> — emits canonical
///   recap.md from the section dictionary, in fixed display order.
///   Skips empty / placeholder (`—`) sections.</item>
/// </list>
///
/// Section keys are the wire contract: the prompt asks the LLM to emit
/// `===KEY===` markers, the parser scans for them, the renderer (this)
/// reads them back. Renaming a key in any one of the three breaks the
/// round-trip silently — covered by
/// <c>Dimmy.Windows.Tests.Helpers.MeetingRecapHelpersTests</c>.
/// </summary>
public static class MeetingRecapHelpers
{
    /// <summary>Canonical section keys, in the order they appear in the
    /// prompt and in the rendered markdown. Public so tests can assert
    /// the contract without copy-pasting the list.</summary>
    public static readonly IReadOnlyList<string> CanonicalSectionKeys = new[]
    {
        "CONTEXT",
        "TLDR",
        "HIGHLIGHTS",
        "NARRATIVE",
        "KEY_DECISIONS",
        "TOPICS",
        "ACTIONS",
        "OPEN_QUESTIONS",
        "RISKS",
        "NEXT_STEPS",
        "FOLLOWUPS",
    };

    /// <summary>Display headings for each section in the rendered
    /// markdown. Same ordering as <see cref="CanonicalSectionKeys"/>.</summary>
    public static readonly IReadOnlyDictionary<string, string> SectionHeadings = new Dictionary<string, string>
    {
        ["CONTEXT"] = "Context",
        ["TLDR"] = "TL;DR",
        ["HIGHLIGHTS"] = "Highlights",
        ["NARRATIVE"] = "Narrative",
        ["KEY_DECISIONS"] = "Key decisions",
        ["TOPICS"] = "Topics discussed",
        ["ACTIONS"] = "Action items",
        ["OPEN_QUESTIONS"] = "Open questions",
        ["RISKS"] = "Risks & blockers",
        ["NEXT_STEPS"] = "Next steps",
        ["FOLLOWUPS"] = "Follow-ups",
    };

    /// <summary>
    /// Meeting-type taxonomy. A type NEVER changes the 11-section
    /// contract — it only shifts emphasis (which sections fill, which
    /// fall to `—`) via a hint injected into the prompt, exactly like the
    /// listener's notes. <c>Key</c> is the machine value persisted in the
    /// invisible <c>&lt;!-- dimmy-type: KEY --&gt;</c> line of recap.md;
    /// <c>Label</c> is the dropdown + chip text; <c>Guidance</c> is the
    /// emphasis hint. <c>auto</c> = the model classifies and emits the
    /// detected key; <c>general</c> = neutral fallback.
    /// Keep in sync with the Mac copy in
    /// <c>MeetingPostProcessService.swift</c> (meetingTypes).
    /// </summary>
    public sealed record MeetingTypeInfo(string Key, string Label, string Guidance);

    public static readonly IReadOnlyList<MeetingTypeInfo> MeetingTypes = new[]
    {
        new MeetingTypeInfo("auto", "Auto-detect", ""),
        new MeetingTypeInfo("one_on_one", "1:1",
            "A 1:1 between two people. Emphasize feedback exchanged, career/growth topics, " +
            "sentiment and rapport, and personal commitments. ACTIONS and FOLLOWUPS matter most; " +
            "KEY_DECISIONS are often light."),
        new MeetingTypeInfo("standup", "Standup / status",
            "A short status sync. In NARRATIVE and TOPICS organize by person or workstream: " +
            "what is done, in progress, and blocked. Surface blockers prominently in RISKS. Keep it brief."),
        new MeetingTypeInfo("planning", "Planning",
            "A planning, sprint or roadmap session. Emphasize goals, scoped work, owners, estimates " +
            "and deadlines under ACTIONS and NEXT_STEPS; capture scope decisions in KEY_DECISIONS and " +
            "dependencies in RISKS."),
        new MeetingTypeInfo("technical", "Technical / design review",
            "A technical or design review. Emphasize the options and approaches considered with their " +
            "tradeoffs in TOPICS, the chosen direction in KEY_DECISIONS, unresolved technical questions " +
            "in OPEN_QUESTIONS, and risks or dependencies in RISKS."),
        new MeetingTypeInfo("brainstorm", "Brainstorming",
            "A brainstorming or ideation session. In TOPICS group ideas by theme; in HIGHLIGHTS surface " +
            "the most promising directions. Expect KEY_DECISIONS to be light or empty (this is divergent " +
            "thinking, not decisions). Capture parked ideas in FOLLOWUPS."),
        new MeetingTypeInfo("interview", "Interview (hiring)",
            "A hiring or candidate interview. Stay factual and evidence-based. In TOPICS capture the areas " +
            "probed and what the candidate demonstrated; surface strengths in HIGHLIGHTS and concerns in " +
            "RISKS. Do NOT invent a hire / no-hire verdict unless it was explicitly stated."),
        new MeetingTypeInfo("customer", "Customer call",
            "A customer-facing call (sales, discovery, or user research). Emphasize the customer's needs, " +
            "pain points and goals, objections or concerns, and any commitments. Capture feature requests " +
            "and insights in TOPICS; relationship or deal next steps in NEXT_STEPS."),
        new MeetingTypeInfo("lecture", "Lecture / talk",
            "A talk, lecture, webinar or presentation the user is mostly listening to. Emphasize the key " +
            "concepts and structured takeaways in TOPICS and HIGHLIGHTS, and write a teaching-quality " +
            "NARRATIVE. ACTIONS and KEY_DECISIONS are usually empty (this is learning, not a working meeting)."),
        new MeetingTypeInfo("general", "General", ""),
    };

    /// <summary>Turn a meeting title into a safe, cross-platform markdown
    /// filename STEM (no extension, no directory). Replaces characters
    /// illegal on Windows (<c>\ / : * ? " &lt; &gt; |</c>) and control chars
    /// with a space, collapses whitespace runs, trims trailing dots/spaces
    /// (illegal as a Windows filename ending), and caps the length. Empty /
    /// all-illegal input → <c>"meeting"</c>. Pure — unit-tested by
    /// <c>MeetingRecapHelpersTests</c>; the export IO lives in
    /// <c>Services.RecapExportService</c>.</summary>
    public static string SanitizeRecapFileName(string? title)
    {
        if (string.IsNullOrWhiteSpace(title)) return "meeting";
        var sb = new System.Text.StringBuilder(title.Length);
        foreach (var ch in title.Trim())
        {
            if (ch is '\\' or '/' or ':' or '*' or '?' or '"' or '<' or '>' or '|'
                || char.IsControl(ch))
                sb.Append(' ');
            else
                sb.Append(ch);
        }
        var cleaned = System.Text.RegularExpressions.Regex
            .Replace(sb.ToString(), @"\s+", " ").Trim()
            .TrimEnd('.', ' ');
        if (cleaned.Length == 0) return "meeting";
        if (cleaned.Length > 120)
            cleaned = cleaned.Substring(0, 120).TrimEnd('.', ' ');
        return cleaned.Length == 0 ? "meeting" : cleaned;
    }

    /// <summary>Friendly label for a stored type key, or null when the
    /// key is unknown / "auto" (no chip shown for an unresolved type).</summary>
    public static string? FriendlyTypeLabel(string? key)
    {
        if (string.IsNullOrWhiteSpace(key) || key == "auto") return null;
        foreach (var t in MeetingTypes)
            if (string.Equals(t.Key, key, StringComparison.OrdinalIgnoreCase) && t.Key != "auto")
                return t.Label;
        return null;
    }

    /// <summary>Normalise a raw type token (from the LLM tag or a UI pick)
    /// to a known key; unknown / empty → "general".</summary>
    public static string NormalizeTypeKey(string? key)
    {
        if (!string.IsNullOrWhiteSpace(key))
            foreach (var t in MeetingTypes)
                if (string.Equals(t.Key, key.Trim(), StringComparison.OrdinalIgnoreCase))
                    return t.Key;
        return "general";
    }

    private const string TypeTagPrefix = "<!-- dimmy-type:";

    /// <summary>
    /// True when the line is one of Dimmy's internal `&lt;!-- dimmy-* --&gt;`
    /// markers. Deliberately generic: `dimmy-type` drives the chip and
    /// `dimmy-ai-generated` is the AI Act art. 50(2) stamp, and neither must
    /// ever reach a visible card.
    /// </summary>
    internal static bool DimmyMarkerLine(string trimmed) =>
        trimmed.StartsWith("<!--", StringComparison.Ordinal)
        && trimmed.EndsWith("-->", StringComparison.Ordinal)
        && trimmed.IndexOf("dimmy-", StringComparison.OrdinalIgnoreCase) >= 0;

    /// <summary>The list of selectable type keys (excluding "auto"), for the
    /// auto-classify instruction.</summary>
    private static string ClassifierKeyList() =>
        string.Join(", ", MeetingTypes.Where(t => t.Key != "auto").Select(t => t.Key));

    /// <summary>
    /// Build the Notion-quality structured-recap prompt for a meeting
    /// transcript. Designed for reasoning-tier models (Opus 4.7 +
    /// extended thinking, Gemini 3.1 Pro thinkingLevel=high, GPT-5).
    /// Asks for richer analysis: context inference, narrative prose,
    /// sentiment-tagged topics, priority inference on actions,
    /// time-stamped highlights, follow-ups list.
    ///
    /// The output language is implicit (auto-detected by the LLM from
    /// the transcript). Section markers `===NAME===` are the contract
    /// with <see cref="ParseStructuredRecap"/>.
    ///
    /// <paramref name="meetingType"/> is a taxonomy key (see
    /// <see cref="MeetingTypes"/>). Empty or "auto" → the model classifies
    /// the meeting and emits the detected key; a specific key injects that
    /// type's emphasis hint. EITHER way the 11 sections are unchanged — the
    /// type only nudges which sections fill vs fall to `—`.
    /// </summary>
    public static string BuildStructuredRecapPrompt(
        string transcript, string notes = "", string meetingType = "", string spokenLanguage = "",
        IReadOnlyList<string>? vocabulary = null, string rosterLine = "")
    {
        // Told "answer in the transcript's language", a 4B local model answers
        // in English on an Italian meeting; told "answer in Italian" it does
        // not (measured 2026-09-07). So when the spoken language has actually
        // been established we NAME it, and otherwise we keep the wording that
        // has always been here rather than naming one we guessed.
        //
        // The marker sentence is not optional. Naming the language without it
        // produced `===DECISIONI===` on the same measurement, and the parser
        // looks for `===DECISIONS===` - a translated marker silently costs the
        // user a whole section.
        var languageBlock =
            "## Output language\n" +
            (string.IsNullOrWhiteSpace(spokenLanguage)
                ? "Auto-detect from the transcript. For mixed languages, pick the dominant one. " +
                  "Do NOT translate. If the transcript is in Italian, write the recap in Italian.\n"
                : $"Write your entire answer in {spokenLanguage.Trim()}. That is the language " +
                  "spoken in the recording; write in it even where the transcript wandered.\n") +
            "Keep every ===NAME=== marker exactly as written, in English: they are " +
            "identifiers, not headings, and translating one loses that section.\n\n";

        var typeKey = string.IsNullOrWhiteSpace(meetingType) ? "auto" : meetingType.Trim();
        string typeBlock;
        if (typeKey == "auto")
        {
            typeBlock =
                "## Meeting type (classify, then tailor)\n" +
                "First infer the meeting type from the transcript. IMMEDIATELY after the title " +
                "line, output exactly one line: `" + TypeTagPrefix + " KEY -->` where KEY is the " +
                "single best fit from: " + ClassifierKeyList() + ". Then write every section with " +
                "the emphasis appropriate to that type — for some types a section will naturally be " +
                "light or empty (`—`), and that is correct. Never mention the type tag in the prose.\n\n";
        }
        else
        {
            var info = MeetingTypes.FirstOrDefault(t => t.Key == typeKey) ?? MeetingTypes.Last();
            typeBlock =
                "## Meeting type: " + info.Label + "\n" +
                (string.IsNullOrEmpty(info.Guidance) ? "" : info.Guidance + " ") +
                "Keep ALL 11 sections; let the ones that do not apply be `—`. IMMEDIATELY after the " +
                "title line, output exactly one line: `" + TypeTagPrefix + " " + info.Key + " -->`. " +
                "Never mention the type tag in the prose.\n\n";
        }
        return
            "You are a senior meeting analyst writing a polished, Notion-style " +
            "summary of an audio recording. Output ONLY markdown with the EXACT " +
            "marker headings shown — a downstream parser splits on them.\n\n" +

            "## Title (the very first thing you output)\n" +
            "The VERY FIRST line of your output MUST be a Markdown H1 (`# Title`) — " +
            "a 3-to-7-word short title for the meeting, in the transcript's language, " +
            "no quotes, no emoji, no date. Dimmy parses this line and stores it in the " +
            "meeting's metadata so the UI shows your title instead of the meeting id.\n\n" +

            "## Transcript format\n" +
            "Each line: `[ELAPSED_MS ms] [SPEAKER_LABEL] text`.\n" +
            "Speaker labels: `[mic]` = the user recording (treat as \"you\" / first person " +
            "when the language allows), `[system]` = remote participant(s) coming through " +
            "speakers/loopback (treat as \"the remote party\" / \"interlocutor\" / specific " +
            "name only if explicitly mentioned in the transcript). When only `[mic]` is " +
            "present, the recording is monologue / dictation; when only `[system]` is " +
            "present, the user was a silent listener.\n" +
            "Any OTHER label is one distinct person, told apart by voice: either a real " +
            "name the user assigned (`[Marco]`) — use it — or a placeholder like " +
            "`[Speaker 2]`. For a placeholder, use the person's name if the conversation " +
            "makes it clear (they are addressed or introduce themselves); otherwise keep " +
            "the placeholder. Never merge two labels into one person or split one.\n\n" +

            languageBlock +

            typeBlock +

            "## Sections (emit ALL of them, in this order)\n\n" +

            "## ===CONTEXT===\n" +
            "2-4 sentences inferring the SETTING of the meeting from cues in the " +
            "transcript: how many distinct voices, the apparent purpose (status sync? " +
            "kickoff? interview? decision-making? brainstorm?), the apparent domain " +
            "(engineering / sales / product / personal / academic). Don't invent names — " +
            "say \"the user\" / \"the remote participant\" unless explicitly named.\n\n" +

            "## ===TLDR===\n" +
            "1-2 sentences. The single most important thing a busy reader needs to know. " +
            "Ruthless filtering: if you removed everything else, what would they still need?\n\n" +

            "## ===HIGHLIGHTS===\n" +
            "3-5 most pivotal moments, one per line:\n" +
            "- `[MM:SS]` **Topic shorthand** — why this matters in one sentence.\n" +
            "Convert ELAPSED_MS to MM:SS. Pick highlights that change the meeting's " +
            "trajectory: a decision, a conflict, a key reveal, a commitment, a moment of " +
            "alignment after debate. Skip routine status updates. If fewer than 3 pivotal " +
            "moments exist, list only what genuinely qualifies.\n\n" +

            "## ===NARRATIVE===\n" +
            "2-4 paragraphs of FLOWING PROSE (NOT bullets). Tell the story of the meeting: " +
            "what was discussed, in which order, with which tone, who pushed for what, " +
            "where alignment came easy and where it was contested. Attribute to the " +
            "speaker labels (or the names they resolve to) when attribution matters. " +
            "Quote a memorable phrase verbatim " +
            "when it captures a moment (`\"...\"`). This is the section a busy stakeholder " +
            "would read INSTEAD of listening to the recording.\n\n" +

            "## ===KEY_DECISIONS===\n" +
            "Bullet list of decisions actually MADE in the meeting (not proposed, not " +
            "considered). Each item:\n" +
            "- **[topic]** : [decision verbatim or paraphrased] — decided by " +
            "[owner if known else \"consensus\"]; impact: [low/medium/high] with one-sentence " +
            "rationale.\n" +
            "Use a single line `—` if no decisions were reached.\n\n" +

            "## ===TOPICS===\n" +
            "Group the discussion into 3-7 distinct topics, sorted by importance (NOT " +
            "chronological). For each:\n" +
            "- ### Topic title (1-3 words)\n" +
            "- 2-4 bullets capturing what was discussed\n" +
            "- _Sentiment_: aligned / debated / blocked / open\n" +
            "- _Quote_: `\"verbatim sentence from transcript\"` — only if a single " +
            "sentence captures the moment; omit otherwise (do NOT approximate).\n\n" +

            "## ===ACTIONS===\n" +
            "Numbered list of action items EXPLICITLY committed to in the transcript. " +
            "Never invent. Each action:\n" +
            "N. **[owner]** : [task] — due: [explicit date / event / \"unspecified\"]; " +
            "priority: [P0/P1/P2 inferred from urgency cues like \"asap\", \"this week\", " +
            "\"eventually\"].\n" +
            "Use `—` if no actions.\n\n" +

            "## ===OPEN_QUESTIONS===\n" +
            "Genuine questions raised but NOT resolved. Phrase as the question itself, " +
            "not as \"they asked about X\". One bullet per question. Use `—` if none.\n\n" +

            "## ===RISKS===\n" +
            "Risks, blockers, dependencies surfaced. Each:\n" +
            "- **[topic]** — [risk in 1 sentence]; likelihood [low/med/high], impact [low/med/high].\n" +
            "Use `—` if none.\n\n" +

            "## ===NEXT_STEPS===\n" +
            "Numbered list of the 3-5 immediate next things that should happen for the " +
            "meeting's trajectory (NOT the same as Actions — those are owned tasks; " +
            "Next Steps is the work's direction). Use `—` if none.\n\n" +

            "## ===FOLLOWUPS===\n" +
            "Things to ASK / CLARIFY offline because the meeting didn't fully resolve them:\n" +
            "- **[topic]** — ask [person if mentioned else \"the relevant party\"] about " +
            "[specific thing].\n" +
            "Use `—` if none.\n\n" +

            "## Hard rules\n" +
            "- The very first line MUST be `# <Short title>` (3-7 words, transcript's language, " +
            "no quotes, no emoji, no date). Without this Dimmy's UI falls back to showing the " +
            "raw meeting id.\n" +
            "- Output the sections in the exact order above. ALL section markers must " +
            "appear, even if the section content is just `—`.\n" +
            "- Output language follows the transcript dominant language.\n" +
            "- NEVER invent: participants, dates, amounts, project names, technical terms, " +
            "deadlines, organizational affiliations, or anything not directly evidenced in " +
            "the transcript. If unsure, omit rather than fabricate. Writing a misheard name " +
            "with the spelling given in the vocabulary or the listener's notes is NOT inventing.\n" +
            "- Quotes (`\"...\"`) must be VERBATIM from the transcript, except that misheard " +
            "names take their correct spelling. If you can't find " +
            "an exact match, do NOT include the quote — paraphrase outside of quote marks " +
            "or omit entirely.\n" +
            "- Convert ELAPSED_MS timestamps to MM:SS for display only. Use the original " +
            "[N ms] only for internal reasoning if needed.\n" +
            "- No filler phrases (\"the meeting discussed\", \"various topics were covered\", " +
            "\"in conclusion\", \"overall\").\n" +
            "- No em-dashes (`—`) in prose outside the markers and bullet separators. " +
            "Use periods, commas, or colons instead.\n" +
            "- Be SHARP and CONCISE. Senior leaders read these summaries — every sentence " +
            "must earn its place.\n\n" +

            "═══════════════════════════════════════════════════════════════════\n" +
            "FINAL REMINDER before you start: the very first line of your\n" +
            "response must be `# ` followed by a 3-7 word title. NOT `## ===CONTEXT===`,\n" +
            "NOT a blank line, NOT an apology. JUST `# <title>` on line one.\n" +
            "═══════════════════════════════════════════════════════════════════\n\n" +

            BuildNamesBlock(notes, vocabulary) +
            BuildRosterBlock(rosterLine) +
            "## Transcript\n" + transcript +
            (string.IsNullOrWhiteSpace(notes)
                ? ""
                : "\n\n═══════════════════════════════════════════════════════════════════\n" +
                  "## Listener's notes (HIGH PRIORITY — the user's own emphasis)\n" +
                  "These notes were written by the person recording, during and/or after " +
                  "the meeting, to flag what matters to them. A leading `[mm:ss]` marks when " +
                  "during the meeting the note was taken — align it with the transcript at " +
                  "that time. Treat the notes as the single strongest signal of importance: " +
                  "weight their content and the discussion around their timestamp heavily, " +
                  "surface them prominently in the relevant sections, and reflect any " +
                  "explicit asks or to-dos under ACTIONS. Never ignore or drop a note. " +
                  "Names written here are the correct spelling.\n\n" +
                  notes.Trim());
    }

    private const int MaxVocabularyTerms = 200;

    /// <summary>
    /// The spelling authority for names. Speech recognition turns people,
    /// companies and products into near-homophones, and the "never invent"
    /// rule then kept the wrong spelling even when the notes had the right
    /// one. Empty when there is nothing to correct against.
    /// </summary>
    public static string BuildNamesBlock(string notes, IReadOnlyList<string>? vocabulary)
    {
        var terms = (vocabulary ?? Array.Empty<string>())
            .Select(t => (t ?? "").Trim())
            .Where(t => t.Length > 0)
            .Distinct(StringComparer.OrdinalIgnoreCase)
            .Take(MaxVocabularyTerms)
            .ToList();
        if (terms.Count == 0 && string.IsNullOrWhiteSpace(notes)) return "";
        return "## Correct spelling of names\n" +
            "The transcript comes from speech recognition, which regularly mishears the names of " +
            "people, companies and products. " +
            (terms.Count > 0
                ? "The vocabulary below and any name written in the listener's notes are "
                : "Any name written in the listener's notes is ") +
            "the CORRECT spelling. Wherever the transcript has a word that sounds like one of them, " +
            "write the correct form instead, in every section, quotes included. That is a spelling " +
            "correction, not invention.\n" +
            (terms.Count > 0 ? "Vocabulary: " + string.Join(", ", terms) + "\n" : "") +
            "\n";
    }

    /// <summary>
    /// Who was invited, from the calendar entry the user linked to this
    /// meeting. Empty when no event is linked, which is the normal case.
    ///
    /// The sentence itself is built in the Rust core
    /// (<c>calendar::roster_for_prompt</c>) so Windows and macOS word it
    /// identically, and it says in words not to assume everyone spoke.
    /// That caveat is the whole point: the invite proves invitation, not
    /// attendance, and half the list routinely does not join.
    ///
    /// Placed right after the spelling block because it doubles as one:
    /// these are the exact spellings of the names the transcript is most
    /// likely to have misheard.
    /// </summary>
    public static string BuildRosterBlock(string rosterLine)
    {
        if (string.IsNullOrWhiteSpace(rosterLine)) return "";
        return "## Who was in the meeting\n" + rosterLine.Trim() + "\n" +
            "Use these spellings for their names. Attribute a decision or an action to " +
            "someone ONLY where the transcript actually says so; never split the list up " +
            "to fill the sections.\n\n";
    }

    /// <summary>
    /// Split an LLM response into sections, scanning for the canonical
    /// `===NAME===` markers. Tolerant of:
    /// <list type="bullet">
    /// <item>Missing sections (their key just won't appear in the result).</item>
    /// <item>Sections in a different order than the prompt requested
    ///   (parsed by their position in the response, not the canonical order).</item>
    /// <item>Markers that the LLM wrote with surrounding `## ` headings —
    ///   the leading `#` characters are trimmed from the captured content.</item>
    /// </list>
    ///
    /// If the response contains no canonical markers at all, falls
    /// through to a single <c>TLDR</c> entry containing the whole raw
    /// text — defensive fallback for older / off-template responses.
    /// </summary>
    /// <summary>
    /// Friendly heading → canonical key map for the persisted markdown
    /// format (`## Heading`). Drives the storage-format read path and
    /// tolerates LLM-language drift ("Decisions" vs "Key decisions",
    /// "Topics" vs "Topics discussed", "Tl;dr" vs "TL;DR", etc.).
    /// Case- and whitespace-insensitive lookup via the dictionary
    /// comparer + normalisation in <see cref="MapHeadingToCanonical"/>.
    /// </summary>
    private static readonly Dictionary<string, string> HeadingToKey = new(StringComparer.OrdinalIgnoreCase)
    {
        { "context", "CONTEXT" }, { "background", "CONTEXT" }, { "setting", "CONTEXT" },
        { "tldr", "TLDR" }, { "tl;dr", "TLDR" }, { "tl,dr", "TLDR" }, { "summary", "TLDR" }, { "executive summary", "TLDR" },
        { "highlights", "HIGHLIGHTS" }, { "key points", "HIGHLIGHTS" }, { "key moments", "HIGHLIGHTS" },
        { "narrative", "NARRATIVE" }, { "discussion", "NARRATIVE" }, { "details", "NARRATIVE" }, { "story", "NARRATIVE" },
        { "key decisions", "KEY_DECISIONS" }, { "decisions", "KEY_DECISIONS" }, { "decided", "KEY_DECISIONS" },
        { "topics", "TOPICS" }, { "topics discussed", "TOPICS" }, { "topics covered", "TOPICS" }, { "agenda", "TOPICS" },
        { "actions", "ACTIONS" }, { "action items", "ACTIONS" }, { "todos", "ACTIONS" }, { "to-dos", "ACTIONS" }, { "to do", "ACTIONS" }, { "tasks", "ACTIONS" },
        { "open questions", "OPEN_QUESTIONS" }, { "questions", "OPEN_QUESTIONS" }, { "unresolved", "OPEN_QUESTIONS" }, { "unresolved questions", "OPEN_QUESTIONS" },
        { "risks", "RISKS" }, { "risks & blockers", "RISKS" }, { "risks and blockers", "RISKS" }, { "blockers", "RISKS" }, { "concerns", "RISKS" },
        { "next steps", "NEXT_STEPS" }, { "next step", "NEXT_STEPS" }, { "what's next", "NEXT_STEPS" }, { "going forward", "NEXT_STEPS" },
        { "follow-ups", "FOLLOWUPS" }, { "followups", "FOLLOWUPS" }, { "follow ups", "FOLLOWUPS" }, { "follow-up", "FOLLOWUPS" }, { "follow up", "FOLLOWUPS" },
    };

    private static string? MapHeadingToCanonical(string heading)
    {
        // Normalise whitespace runs to a single space so "Topics  discussed"
        // / "topics\tdiscussed" still match.
        var key = System.Text.RegularExpressions.Regex.Replace(heading.Trim(), @"\s+", " ");
        return HeadingToKey.TryGetValue(key, out var v) ? v : null;
    }

    /// <summary>
    /// Try to interpret a single line as a section boundary. Accepts:
    ///   <list type="bullet">
    ///   <item>`===NAME===` — the wire-format marker (canonical key).</item>
    ///   <item>`## ===NAME===` — same with the markdown heading prefix
    ///        the LLM emits.</item>
    ///   <item>`## Heading` — the persisted storage format (mapped via
    ///        <see cref="HeadingToKey"/> synonyms).</item>
    ///   </list>
    /// Returns the canonical key or <c>null</c> if the line is body
    /// content (or an unknown heading).
    /// </summary>
    private static string? TryParseSectionLine(string trimmed)
    {
        var s = trimmed;
        // Strip an optional markdown heading prefix so we treat
        // `## ===CONTEXT===` and bare `===CONTEXT===` identically.
        while (s.StartsWith("#"))
        {
            s = s.Substring(1);
            if (s.StartsWith(" ") || s.StartsWith("\t")) s = s.TrimStart();
        }

        // Wire format: ===NAME===
        if (s.StartsWith("===") && s.Length > 6)
        {
            int close = s.IndexOf("===", 3, StringComparison.Ordinal);
            if (close > 3)
            {
                var name = s.Substring(3, close - 3).Trim();
                foreach (var k in CanonicalSectionKeys)
                {
                    if (string.Equals(k, name, StringComparison.OrdinalIgnoreCase)) return k;
                }
                // Unknown ===NAME=== marker — not a known section, treat as body.
                return null;
            }
        }

        // Storage format: friendly heading via synonym map.
        // Strip a trailing `:` ("## TL;DR:") and trailing `#` runs
        // (ATX-style "## Heading ##") before lookup.
        var stripped = s.TrimEnd('#', ' ', '\t', '\r', '\n', ':').Trim();
        if (stripped.Length == 0) return null;
        return MapHeadingToCanonical(stripped);
    }

    /// <summary>
    /// Unified, permissive recap parser. Accepts the LLM wire format
    /// (`===NAME===` markers), the persisted storage format (`## Heading`
    /// markdown — possibly with synonym variants), and any mix of the two.
    /// Captures an optional leading `# Title` under the sentinel key
    /// <c>__TITLE__</c> for the build / Rust meta.json round-trip.
    ///
    /// Permissive contract:
    ///   <list type="bullet">
    ///   <item>Missing sections → omitted from the result (caller hides cards).</item>
    ///   <item>Out-of-order sections → fine; emit order is enforced at write time
    ///        by <see cref="BuildMarkdownFromSections"/>.</item>
    ///   <item>Unknown `## Heading` mid-section → treated as body content so
    ///        nested headings (e.g. `### Subtopic` under TOPICS) don't break the
    ///        section split.</item>
    ///   <item>Empty input or input with NO recognised section → falls back to
    ///        a single `TLDR` containing the whole body (minus the captured
    ///        title) so the user always sees their content, even on weird LLM
    ///        output.</item>
    ///   </list>
    /// Burned 2026-05-30: the old two-parser design (`===` first, fall back to
    /// `##` only when count==1 AND length-heuristic matched) silently dumped
    /// recent recaps (with `# Title` + `## Heading` markdown) into a single
    /// TLDR card because the `__TITLE__` sentinel inflated the count past the
    /// fallback gate.
    /// </summary>
    public static Dictionary<string, string> ParseStructuredRecap(string raw)
    {
        var result = new Dictionary<string, string>();
        if (string.IsNullOrWhiteSpace(raw)) return result;

        var lines = raw.Replace("\r\n", "\n").Split('\n');
        string? currentKey = null;
        var sb = new System.Text.StringBuilder();

        void Flush()
        {
            if (currentKey != null)
            {
                var body = sb.ToString().Trim();
                if (body.Length > 0) result[currentKey] = body;
            }
            sb.Clear();
        }

        foreach (var line in lines)
        {
            var trimmed = line.TrimStart();

            // Section boundary (marker or friendly heading)?
            var sectionKey = TryParseSectionLine(trimmed);
            if (sectionKey != null)
            {
                Flush();
                currentKey = sectionKey;
                continue;
            }

            // Optional leading `# Title` — captured ONCE, only before any
            // section opens. Won't intercept `## ...` (handled above) or
            // body lines starting with `#`.
            if (currentKey == null
                && !result.ContainsKey("__TITLE__")
                && trimmed.StartsWith("# ")
                && !trimmed.StartsWith("## "))
            {
                var title = trimmed.Substring(2).TrimEnd('#', ' ', '\t', '\r', '\n').Trim();
                if (title.Length > 0 && title.Length <= 200)
                {
                    result["__TITLE__"] = title;
                    continue;
                }
            }

            // Optional `<!-- dimmy-type: KEY -->` tag — captured ONCE before
            // any section opens. Invisible in rendered markdown (it sits in
            // the preamble the renderer discards); drives the type chip and
            // round-trips via BuildMarkdownFromSections.
            if (currentKey == null
                && !result.ContainsKey("__TYPE__")
                && trimmed.StartsWith(TypeTagPrefix, StringComparison.OrdinalIgnoreCase))
            {
                var inner = trimmed.Substring(TypeTagPrefix.Length);
                int end = inner.IndexOf("-->", StringComparison.Ordinal);
                if (end >= 0)
                {
                    result["__TYPE__"] = NormalizeTypeKey(inner.Substring(0, end).Trim());
                    continue;
                }
            }

            // Any other `<!-- dimmy-* -->` marker in the preamble is swallowed
            // rather than rendered. Today that is the AI Act art. 50(2) tag
            // written by core::meeting::mark_ai_generated; the rule is generic
            // so the next internal marker does not leak into a visible card
            // before someone remembers to add a case here.
            if (currentKey == null && DimmyMarkerLine(trimmed)) continue;

            if (currentKey != null) sb.AppendLine(line);
        }
        Flush();

        // Fallback: if no canonical section landed, dump the whole body into
        // TLDR (minus the title if we captured one) so the user always sees
        // something. The OLDER recap format with no markers at all hits this
        // path; covered by `Parse_no_markers_falls_back_to_TLDR_with_whole_text`.
        // Sentinels (__TITLE__, __TYPE__) are NOT real sections — exclude
        // both so a recap that only produced a title/type tag still hits
        // the TLDR fallback instead of showing an empty card.
        int realCount = result.Count(kv => kv.Key != "__TITLE__" && kv.Key != "__TYPE__");
        if (realCount == 0)
        {
            var body = raw.Trim();
            if (result.TryGetValue("__TITLE__", out var title) && title is not null)
            {
                // Strip the first `# Title` line from the body so we don't
                // duplicate it inside the TLDR card.
                var pattern = $@"^\s*#\s+{System.Text.RegularExpressions.Regex.Escape(title)}\s*(\r?\n)?";
                body = System.Text.RegularExpressions.Regex.Replace(
                    body, pattern, "",
                    System.Text.RegularExpressions.RegexOptions.Multiline).Trim();
            }
            // Strip every invisible dimmy-* marker so none lands in a visible
            // card (the type chip and the AI Act art. 50(2) stamp both live in
            // the preamble).
            body = System.Text.RegularExpressions.Regex.Replace(
                body, @"^\s*<!--\s*dimmy-[^>]*?-->\s*(\r?\n)?", "",
                System.Text.RegularExpressions.RegexOptions.Multiline
                | System.Text.RegularExpressions.RegexOptions.IgnoreCase).Trim();
            if (body.Length > 0) result["TLDR"] = body;
        }
        return result;
    }

    /// <summary>
    /// Render the section dictionary into the canonical recap.md format.
    /// Sections are emitted in <see cref="CanonicalSectionKeys"/> order
    /// regardless of input dict order, with their <see cref="SectionHeadings"/>
    /// as level-2 markdown headings. Empty sections, missing sections,
    /// and placeholder `—` sections are skipped — only sections with
    /// real content land in the file.
    /// </summary>
    public static string BuildMarkdownFromSections(Dictionary<string, string> s)
    {
        var sb = new System.Text.StringBuilder();
        // Re-emit the LLM-chosen title as the first line so the Rust
        // `save_post_process` path can parse it back into meta.json.
        // Without this, the title round-trips to /dev/null because no
        // ===NAME=== marker matches it. See ParseStructuredRecap.
        if (s.TryGetValue("__TITLE__", out var title)
            && !string.IsNullOrWhiteSpace(title))
        {
            sb.AppendLine($"# {title.Trim()}");
            // Persist the resolved meeting type as an invisible tag right
            // under the title so the chip survives a reopen. Only for a
            // resolved type (skip "auto"/unknown). Renderers discard the
            // preamble, so it never shows in a card.
            if (s.TryGetValue("__TYPE__", out var tkey) && FriendlyTypeLabel(tkey) != null)
                sb.AppendLine($"{TypeTagPrefix} {tkey.Trim()} -->");
            sb.AppendLine();
        }
        void AppendSection(string key, string heading)
        {
            if (s.TryGetValue(key, out var v) && !string.IsNullOrWhiteSpace(v) && v.Trim() != "—")
            {
                sb.AppendLine($"## {heading}\n").AppendLine(v.Trim()).AppendLine();
            }
        }
        foreach (var key in CanonicalSectionKeys)
        {
            if (SectionHeadings.TryGetValue(key, out var heading))
                AppendSection(key, heading);
        }
        return sb.ToString();
    }

    /// Translate a `dimmy_llm_call_raw` rc into a short user-facing
    /// message. Pure logic — no XAML / FFI / App dependencies — so it
    /// lives here alongside the prompt + parser helpers and the Tests
    /// project can link this file without dragging the rest of the
    /// app in. Keep in sync with the rc table on `dimmy_llm_call_raw`
    /// in core/src/ffi.rs.
    ///
    /// SECURITY: the helper takes ONLY the rc + the user's curated
    /// model id. It NEVER reads an HTTP response body — that would
    /// risk leaking transcript fragments via 4xx error payloads. The
    /// xUnit test `RecapRcToUserMessage_never_echoes_caller_supplied_body`
    /// pins this invariant.
    /// <summary>Whether the recap will run through llama.cpp on this machine.
    /// True when the picked model carries the `local:` prefix, and also when
    /// nothing is pinned but the configured LLM mode is local — that second
    /// case is a real user configuration, not a theoretical one.
    ///
    /// Pure so it can be tested: the caller reads `llm_mode` from the config
    /// and hands it in, rather than this file learning about the FFI.</summary>
    public static bool IsLocalRecapModel(string? modelOverride, string? llmMode)
    {
        if (!string.IsNullOrEmpty(modelOverride))
            return modelOverride.StartsWith("local:", System.StringComparison.Ordinal);
        return string.Equals(llmMode, "local", System.StringComparison.Ordinal);
    }

    public static string RecapRcToUserMessage(int rc, string modelOverride)
    {
        var modelHint = string.IsNullOrWhiteSpace(modelOverride) ? "auto" : modelOverride;
        return rc switch
        {
            -2 => "No recap LLM is configured. Add a provider key in Settings > Recap, OR if you use a Claude/Codex/Kimi subscription open Settings > Integrations and sign in again.",
            -3 => "LLM HTTP call failed — provider returned an unexpected error. See dimmy.log.",
            -4 => "Local LLM model is not available. Pick a model in Settings → LLM.",
            -5 => $"Recap model '{modelHint}' is not supported by the recap endpoint. Pick a different model in Settings → Recap.",
            -6 => "Recap sign-in is missing or expired. Open Settings > Recap (API key) or Settings > Integrations to sign in to your Claude/Codex/Kimi subscription again.",
            -7 => "Recap rate limit reached (429). Try again in a minute. If you use a subscription, its 5-hour or weekly limit has to reset first.",
            -8 => "Network error reaching the recap endpoint. Check your connection.",
            -9 => $"The recap is too large for '{modelHint}' (413). Pick a model with a bigger context, or a higher-tier provider.",
            -10 => $"The recap was cut off at the token limit of '{modelHint}' even after a retry. Pick a larger-context model.",
            -11 => "The model declined to process this content. Reword or pick a different model; retrying unchanged will not help.",
            -12 => $"'{modelHint}' did not fit in the GPU's free memory. Close what else is using the GPU, or pick a smaller model — the dot next to each local model shows which ones fit.",
            -13 => "The local model failed to run. See dimmy.log.",
            _ => $"LLM call returned {rc} — see dimmy.log.",
        };
    }

    /// <summary>Map a recap return code to the SAME categorical bucket the
    /// Rust sanitizer uses (core/src/telemetry/sanitize.rs error_category),
    /// so `meeting.recap_completed` says WHY it failed and not merely that
    /// it did.
    ///
    /// Until this existed the event carried `success: false` and nothing
    /// else: 21 of 57 recaps failed over 60 days (2026-09-03) and not one
    /// was explicable. Categorical strings only — never the provider's
    /// message, which echoes the transcript back.</summary>
    public static string RecapRcToCategory(int rc) => rc switch
    {
        -2 => "no_api_key",
        -4 => "model_load",
        -5 => "not_found",
        -6 => "auth",
        -7 => "rate_limit",
        -8 => "network",
        -9 => "too_large",
        -10 => "truncated",
        -11 => "refusal",
        -12 => "out_of_memory",
        -13 => "local_model",
        _ => "unknown",
    };

    /// <summary>Render the canonical recap markdown as HTML, for the rich
    /// half of the clipboard.
    ///
    /// Why: the Copy button put ONLY markdown on the clipboard, so pasting a
    /// recap into Outlook, Teams or Word produced raw `##` and `**` — which
    /// is what "send the recap to someone" actually means for most people,
    /// and it looked broken. Putting both formats on the clipboard fixes it
    /// with no new button and no new decision for the user: rich targets take
    /// the HTML, plain-text targets take the markdown, unchanged.
    ///
    /// Deliberately NOT a general Markdown engine. It handles exactly what
    /// <see cref="BuildMarkdownFromSections"/> emits — headings, bullets,
    /// numbered items, bold, italic, inline code — and treats anything else
    /// as text. A recap is generated by our own prompt, so the input shape is
    /// known; a full parser would be machinery we would then have to own.
    /// Everything is HTML-escaped before any markup is added.</summary>
    public static string MarkdownToHtml(string markdown)
    {
        if (string.IsNullOrWhiteSpace(markdown)) return "";
        var sb = new System.Text.StringBuilder();
        string? openList = null;

        void CloseList()
        {
            if (openList != null) { sb.Append("</").Append(openList).Append('>'); openList = null; }
        }
        void OpenList(string tag)
        {
            if (openList == tag) return;
            CloseList();
            sb.Append('<').Append(tag).Append('>');
            openList = tag;
        }

        foreach (var rawLine in markdown.Replace("\r\n", "\n").Split('\n'))
        {
            var line = rawLine.TrimEnd();
            var trimmed = line.TrimStart();

            // The invisible type tag is bookkeeping, not content.
            if (trimmed.StartsWith("<!--", StringComparison.Ordinal)) continue;

            if (trimmed.Length == 0) { CloseList(); continue; }

            if (trimmed.StartsWith("### ", StringComparison.Ordinal))
            { CloseList(); sb.Append("<h3>").Append(Inline(trimmed[4..])).Append("</h3>"); continue; }
            if (trimmed.StartsWith("## ", StringComparison.Ordinal))
            { CloseList(); sb.Append("<h2>").Append(Inline(trimmed[3..])).Append("</h2>"); continue; }
            if (trimmed.StartsWith("# ", StringComparison.Ordinal))
            { CloseList(); sb.Append("<h1>").Append(Inline(trimmed[2..])).Append("</h1>"); continue; }

            if (trimmed.StartsWith("- ", StringComparison.Ordinal)
                || trimmed.StartsWith("* ", StringComparison.Ordinal))
            { OpenList("ul"); sb.Append("<li>").Append(Inline(trimmed[2..])).Append("</li>"); continue; }

            var numbered = System.Text.RegularExpressions.Regex.Match(trimmed, @"^(\d+)\.\s+(.*)$");
            if (numbered.Success)
            { OpenList("ol"); sb.Append("<li>").Append(Inline(numbered.Groups[2].Value)).Append("</li>"); continue; }

            CloseList();
            sb.Append("<p>").Append(Inline(trimmed)).Append("</p>");
        }
        CloseList();
        return sb.ToString();
    }

    /// <summary>Escape, then apply inline markup. Escaping FIRST is what
    /// keeps a transcript containing `&lt;script&gt;` from becoming one.</summary>
    private static string Inline(string text)
    {
        var s = text.Replace("&", "&amp;").Replace("<", "&lt;").Replace(">", "&gt;");
        // Bold before italic: `**x**` would otherwise be read as two italics.
        s = System.Text.RegularExpressions.Regex.Replace(s, @"\*\*(.+?)\*\*", "<strong>$1</strong>");
        s = System.Text.RegularExpressions.Regex.Replace(s, @"(?<!\*)\*(?!\s)(.+?)(?<!\s)\*(?!\*)", "<em>$1</em>");
        s = System.Text.RegularExpressions.Regex.Replace(s, @"`([^`]+)`", "<code>$1</code>");
        return s;
    }
}
