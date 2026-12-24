//! Calendar context for a meeting: which appointment was this, and who was in it.
//!
//! A recap says what was decided. It cannot say who committed to what,
//! because Dimmy hears two audio channels (you, and everybody else) and
//! no names. Speaker diarisation was measured and rejected — see
//! `core/src/bin/diarize_probe.rs`, where a local embedding pipeline gave
//! statistically identical distance distributions for a one-voice and a
//! two-voice file. The roster has to come from somewhere else, and the
//! only place that actually knows it is the calendar invite.
//!
//! ## Why this borrows an OAuth instead of building one
//!
//! Reading a calendar means OAuth: an app registration, PKCE, a loopback
//! listener, refresh-token lifecycle, and for Google a sensitive-scope
//! review with a video demo. [`crate::confluence`] (line 18) records the
//! house position on exactly that cost, and it says no.
//!
//! So this module does not hold a credential at all. It asks the user's
//! OWN `claude` CLI, which already carries the claude.ai connectors, to
//! talk to the calendar and hand back JSON. Measured on 2026-09-23
//! against a real Outlook tenant: `outlook_calendar_search` lists the
//! day's events, `read_resource` on an event fills `attendees[].name`,
//! and the round trip costs 19-29 s.
//!
//! The consequences are real and are the reason every entry point here
//! degrades to "no context" rather than to an error:
//!
//! - It works only for users on the Claude subscription backend.
//! - It works only if they authorised the connector IN THE CLI's own
//!   store. Authorising on claude.ai is not enough (verified: the CLI
//!   reported zero connector tools until `/mcp` was run). Dimmy can
//!   neither start nor repair that authorisation, only detect it.
//! - The grant may be read-only. The tested tenant returned
//!   `Calendars.Read` + `Mail.Read` and refused `outlook_create_draft`,
//!   which is why nothing here writes anything anywhere.
//!
//! ## What is trusted to the model, and what is not
//!
//! The model is used as a TRANSPORT, not as a judge. It fetches the
//! day's events and returns them verbatim as JSON. Every decision made
//! on top — which event overlaps the recording, by how much, which one
//! wins — is [`rank_candidates`], which is pure arithmetic in Rust with
//! its own tests. A roster ends up in a document the user forwards to
//! other people; "the model picked the right meeting" is not a standard
//! that survives contact with that.
//!
//! Nothing here is ever fed to telemetry. Attendee names and addresses
//! are personal data; see the privacy rules in CLAUDE.md.

use crate::error::{IntegrationError, TranscribeError};
use serde::{Deserialize, Serialize};
use std::process::Command;
#[cfg(not(target_os = "macos"))]
use std::process::Stdio;
use std::time::Duration;

/// How long the CLI round trip may take before we give up and report no
/// context. Measured at 19-29 s over three runs against a live tenant;
/// 120 s leaves room for a cold connector handshake without ever
/// becoming a hang the user has to watch.
pub const FETCH_TIMEOUT_SECS: u64 = 120;

/// One invited person. `name` is best-effort: `outlook_calendar_search`
/// returns addresses only, and the display name needs a second call per
/// event, so a fetch that could not afford it leaves this empty.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attendee {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub email: String,
}

impl Attendee {
    /// What goes in front of the recap model: the name when we have one,
    /// the local part of the address when we do not. The full address is
    /// never put in a prompt — it adds nothing to a summary and it is the
    /// most sensitive field we hold.
    pub fn display(&self) -> String {
        let name = self.name.trim();
        if !name.is_empty() {
            return name.to_string();
        }
        let email = self.email.trim();
        match email.split('@').next() {
            Some(local) if !local.is_empty() => local.to_string(),
            _ => String::new(),
        }
    }
}

/// A calendar entry as the connector reported it. Times are unix seconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarEvent {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub title: String,
    pub start_unix: i64,
    pub end_unix: i64,
    #[serde(default)]
    pub attendees: Vec<Attendee>,
    /// How many people were invited, when the names themselves could not
    /// be returned.
    ///
    /// A head count is not personal data, and an organisation that
    /// forbids handing out employees' names and addresses has no reason
    /// to withhold it. Keeping the two apart is what lets this still work
    /// under that policy instead of failing whole: "this meeting, 10
    /// invited" beats nothing at all. Measured 2026-09-24, where the CLI
    /// refused the names and the entire lookup was thrown away with them.
    #[serde(default)]
    pub attendee_count: Option<i64>,
    #[serde(default)]
    pub organizer: String,
}

impl CalendarEvent {
    /// How many people were invited, from whichever source we have. The
    /// named list wins when it exists, because it is the thing we counted.
    pub fn invited_count(&self) -> i64 {
        if !self.attendees.is_empty() {
            return self.attendees.len() as i64;
        }
        self.attendee_count.unwrap_or(0).max(0)
    }
}

/// An event ranked against a recording window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    pub event: CalendarEvent,
    /// Minutes the event and the recording were both running.
    pub overlap_mins: i64,
    /// Overlap as a fraction of the SHORTER of the two spans, 0..=100.
    /// A five-minute stand-up fully inside a two-hour recording scores
    /// 100 here and four minutes on `overlap_mins`; ranking on minutes
    /// alone would bury it under any long event that merely grazes.
    pub coverage_pct: i64,
    /// Why this event is being offered, so the host can word the row
    /// honestly instead of pretending one number means three things:
    /// `overlap` (the recording has ended and they share a span),
    /// `current` (still recording, and this invite contains right now),
    /// `nearby` (still recording, and this invite is about to start).
    pub match_kind: String,
}

/// Whether the borrowed connector is usable right now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectorStatus {
    pub available: bool,
    /// Stable machine-readable cause, for the host to map to its own copy:
    /// `ok`, `cli_missing`, `not_logged_in`, `rate_limit`,
    /// `connector_not_authorised`, `probe_failed`.
    pub reason: String,
    /// Which calendars the connector reaches, as the user knows them
    /// ("Microsoft 365", "Google Calendar"), so Settings can say what is
    /// linked instead of a bare "Connected". Empty when unavailable.
    #[serde(default)]
    pub providers: Vec<String>,
}

impl ConnectorStatus {
    fn unavailable(reason: &str) -> Self {
        Self {
            available: false,
            reason: reason.to_string(),
            providers: Vec::new(),
        }
    }
}

/// Minutes during which both spans were running. Zero when they do not
/// touch. Both spans are half-open: an event ending exactly when the
/// recording starts overlaps by nothing, which is the answer a user
/// expects for back-to-back calls.
pub fn overlap_minutes(a_start: i64, a_end: i64, b_start: i64, b_end: i64) -> i64 {
    assert!(a_end >= a_start, "span A ends before it starts");
    assert!(b_end >= b_start, "span B ends before it starts");
    let start = a_start.max(b_start);
    let end = a_end.min(b_end);
    if end <= start {
        return 0;
    }
    let mins = (end - start) / 60;
    assert!(mins >= 0, "overlap must not be negative");
    mins
}

/// Rank the day's events against a recording window, best first.
///
/// Events that do not overlap at all are dropped: offering the user a
/// meeting that had already finished is noise, and the picker always
/// carries an explicit "none of these" anyway.
///
/// Ties break on the shorter event, because a specific 30-minute invite
/// describes a recording better than the all-day block it sits inside.
pub fn rank_candidates(rec_start: i64, rec_end: i64, events: &[CalendarEvent]) -> Vec<Candidate> {
    assert!(rec_end >= rec_start, "recording ends before it starts");

    let rec_mins = (rec_end - rec_start) / 60;
    let mut out: Vec<Candidate> = events
        .iter()
        .filter(|e| e.end_unix >= e.start_unix)
        .filter_map(|e| {
            let overlap = overlap_minutes(rec_start, rec_end, e.start_unix, e.end_unix);
            if overlap <= 0 {
                return None;
            }
            let ev_mins = (e.end_unix - e.start_unix) / 60;
            let shorter = rec_mins.min(ev_mins).max(1);
            let coverage = ((overlap * 100) / shorter).min(100);
            Some(Candidate {
                event: e.clone(),
                overlap_mins: overlap,
                coverage_pct: coverage,
                match_kind: "overlap".to_string(),
            })
        })
        .collect();

    out.sort_by(|a, b| {
        b.coverage_pct
            .cmp(&a.coverage_pct)
            .then(b.overlap_mins.cmp(&a.overlap_mins))
            .then(
                (a.event.end_unix - a.event.start_unix)
                    .cmp(&(b.event.end_unix - b.event.start_unix)),
            )
            .then(a.event.start_unix.cmp(&b.event.start_unix))
    });

    for c in &out {
        assert!(c.overlap_mins > 0, "a ranked candidate must overlap");
        assert!(
            (0..=100).contains(&c.coverage_pct),
            "coverage must be a percentage"
        );
    }
    out
}

/// The local calendar day a unix timestamp falls on, plus the host's
/// offset from UTC in minutes at that moment.
///
/// Both halves matter and neither can be skipped. The day is what we ask
/// the connector for, and it has to be the day the user's calendar shows,
/// not the UTC one — a 01:30 call in Rome is the previous day in UTC, and
/// asking for the wrong day returns an empty list rather than an error,
/// which is the worst possible failure because it looks like "you had
/// nothing on". The offset goes in the prompt so the model resolves
/// boundaries the same way.
pub fn local_day_and_offset(unix_secs: i64) -> (String, i32) {
    use chrono::{Local, Offset, TimeZone};
    match Local.timestamp_opt(unix_secs, 0) {
        chrono::LocalResult::Single(dt) | chrono::LocalResult::Ambiguous(dt, _) => {
            let day = dt.format("%Y-%m-%d").to_string();
            let offset_mins = dt.offset().fix().local_minus_utc() / 60;
            (day, offset_mins)
        }
        // A timestamp inside a DST spring-forward gap has no local
        // reading. Falling back to UTC keeps the fetch going with a day
        // that is wrong by at most one hour's worth of edge case.
        chrono::LocalResult::None => {
            let dt = chrono::DateTime::from_timestamp(unix_secs, 0).unwrap_or_default();
            (dt.format("%Y-%m-%d").to_string(), 0)
        }
    }
}

/// Local wall-clock HH:MM for a unix timestamp, for putting a recording's
/// own window in front of the model.
fn local_hhmm(unix_secs: i64) -> String {
    use chrono::{Local, TimeZone};
    match Local.timestamp_opt(unix_secs, 0) {
        chrono::LocalResult::Single(dt) | chrono::LocalResult::Ambiguous(dt, _) => {
            dt.format("%H:%M").to_string()
        }
        chrono::LocalResult::None => "?".to_string(),
    }
}

/// How far ahead an invite may start and still be offered to a
/// recording already in progress. People join a call before the invite
/// begins and start recording then; fifteen minutes is the widest gap
/// where "you are probably about to be in this" is still true rather
/// than a guess about the rest of the afternoon.
pub const NEARBY_WINDOW_SECS: i64 = 15 * 60;

/// Rank events for a recording that has NOT finished yet.
///
/// Overlap is undefined here: the recording has no end, so the shared
/// span is one instant and every ranking built on it collapses. The
/// question a user is actually asking mid-call is different — "which
/// meeting am I in right now?" — so this answers that one: invites that
/// contain this moment, shortest first, then invites about to start.
pub fn rank_in_progress(now: i64, events: &[CalendarEvent]) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = events
        .iter()
        .filter(|e| e.end_unix >= e.start_unix)
        .filter_map(|e| {
            let duration_mins = (e.end_unix - e.start_unix) / 60;
            if e.start_unix <= now && now < e.end_unix {
                Some(Candidate {
                    event: e.clone(),
                    overlap_mins: duration_mins,
                    coverage_pct: 100,
                    match_kind: "current".to_string(),
                })
            } else if e.start_unix > now && e.start_unix - now <= NEARBY_WINDOW_SECS {
                Some(Candidate {
                    event: e.clone(),
                    overlap_mins: duration_mins,
                    coverage_pct: 0,
                    match_kind: "nearby".to_string(),
                })
            } else {
                None
            }
        })
        .collect();

    out.sort_by(|a, b| {
        // Happening now beats about to happen, always.
        b.coverage_pct.cmp(&a.coverage_pct).then_with(|| {
            match (a.match_kind.as_str(), b.match_kind.as_str()) {
                ("current", "current") => a.overlap_mins.cmp(&b.overlap_mins),
                _ => a.event.start_unix.cmp(&b.event.start_unix),
            }
        })
    });
    out
}

/// Rank whatever we can, given what we know about the recording.
///
/// `ended_at` is `None` while the meeting is still being recorded. The
/// two cases answer different questions and are deliberately not merged
/// into one formula with a fudge factor.
pub fn rank_for_meeting(
    started_at: i64,
    ended_at: Option<i64>,
    now: i64,
    events: &[CalendarEvent],
) -> Vec<Candidate> {
    match ended_at {
        Some(end) if end > started_at => rank_candidates(started_at, end, events),
        _ => rank_in_progress(now, events),
    }
}

/// The roster line handed to the recap prompt, or an empty string when
/// there is nobody to name.
///
/// Deliberately names people and does NOT claim who spoke. The calendar
/// knows who was invited; half of them do not join and somebody unlisted
/// often does. Saying "these people were invited" is true and is enough
/// for the model to attribute an action item when a name is spoken out
/// loud, which is how the recap already works.
pub fn roster_for_prompt(event: &CalendarEvent) -> String {
    let names: Vec<String> = event
        .attendees
        .iter()
        .map(|a| a.display())
        .filter(|s| !s.is_empty())
        .collect();
    if names.is_empty() {
        return String::new();
    }
    format!(
        "Invited to this meeting (from the calendar invite, not from the audio \
         — do not assume all of them spoke, and do not invent attributions): {}.",
        names.join(", ")
    )
}

/// The prompt that turns the CLI into a calendar transport.
///
/// Strict JSON and nothing else, because the answer is parsed and any
/// prose around it is a parse failure rather than a partial success.
fn fetch_prompt(day_iso: &str, tz_note: &str, window_note: &str) -> String {
    format!(
        "Use the Microsoft 365 (Outlook) connector, or the Google Calendar connector \
if Microsoft 365 is unavailable, to read my calendar for {day_iso}{tz_note}.\n\n\
{window_note}\
STEP 2 — for each event you listed, also READ the event itself \
(read_resource, or the equivalent get-event call): the SEARCH tool returns an \
empty or address-only attendee list, and reading the event fills in who was \
invited.\n\n\
Always set `attendee_count` to how many people were invited. Fill `attendees` \
with their `name` and `email` as well WHERE YOU ARE PERMITTED TO. Where you \
are not — an organisation policy on personal data, for instance — leave \
`attendees` empty, still give `attendee_count`, and still answer with ok \
true. A head count is not a failure; refusing the whole answer is.\n\n\
Answer with ONE JSON object and nothing else, no prose, no code fence:\n\
{{\"ok\":true,\"events\":[{{\"id\":\"<opaque id>\",\"title\":\"<subject>\",\
\"start_unix\":<unix seconds>,\"end_unix\":<unix seconds>,\
\"attendee_count\":<how many were invited>,\
\"attendees\":[{{\"name\":\"<display name or empty>\",\"email\":\"<address>\"}}],\
\"organizer\":\"<display name or empty>\"}}]}}\n\n\
If the calendar was read and the day has no events, answer exactly:\n\
{{\"ok\":true,\"events\":[]}}\n\n\
If no connector is authorised, or it could not be read, answer exactly one of:\n\
{{\"ok\":false,\"error\":\"not_authorised\"}}\n\
{{\"ok\":false,\"error\":\"failed\"}}"
    )
}

#[derive(Deserialize)]
struct FetchEnvelope {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    events: Vec<CalendarEvent>,
    #[serde(default)]
    error: String,
}

/// Pull the JSON object out of whatever the CLI printed.
///
/// The prompt asks for bare JSON, and in testing that is what comes
/// back, but a model that decides to wrap it in a code fence or add a
/// sentence must not cost the user the feature. Anything with no
/// balanced object in it is a failure, not a guess.
pub fn extract_json(raw: &str) -> Option<&str> {
    let start = raw.find('{')?;
    let bytes = raw.as_bytes();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate().skip(start) {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&raw[start..=i]);
                }
            }
            _ => {}
        }
    }
    None
}

/// Parse a CLI answer into events, rejecting anything shaped wrong.
///
/// The answer itself never enters the error: a model asked for a reason
/// answers with the neighbouring appointments, and serde quotes the value
/// it could not read.
pub fn parse_events(raw: &str) -> Result<Vec<CalendarEvent>, IntegrationError> {
    let json = extract_json(raw).ok_or_else(|| {
        IntegrationError::new("no_json", "Claude answered without any calendar data")
    })?;
    let env: FetchEnvelope = serde_json::from_str(json).map_err(|_| {
        IntegrationError::new("bad_json", "Claude's calendar answer could not be read")
    })?;
    if !env.ok {
        let why = env.error.to_ascii_lowercase();
        return Err(if why.contains("authori") {
            IntegrationError::new(
                "connector_not_authorised",
                "the calendar connector is not authorised in the Claude CLI",
            )
        } else {
            IntegrationError::new("connector_failed", "the calendar could not be read")
        });
    }
    // A zero-length day is a legitimate answer, an event with no span is not.
    let events: Vec<CalendarEvent> = env
        .events
        .into_iter()
        .filter(|e| e.end_unix >= e.start_unix && e.start_unix > 0)
        .collect();
    Ok(events)
}

#[cfg(target_os = "windows")]
fn hide_console(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    // CREATE_NO_WINDOW: Dimmy is a GUI app with no parent console, so
    // without this every fetch flashes a black cmd window.
    cmd.creation_flags(0x08000000);
}

#[cfg(not(target_os = "windows"))]
fn hide_console(_cmd: &mut Command) {}

/// Run one `claude --print` turn with the connector tools unlocked.
///
/// `--permission-mode bypassPermissions` is required and is not a
/// shortcut: in print mode every MCP tool is refused by default, and a
/// non-interactive session has nobody to answer the prompt. Verified on
/// 2026-09-23 — without it the CLI answers "the call was blocked because
/// permission is missing" and returns no data.
fn run_cli(prompt: &str, timeout: Duration) -> Result<String, IntegrationError> {
    let binary = crate::claude_code::detect_binary().ok_or_else(|| {
        IntegrationError::new("not_installed", "the Claude Code CLI is not installed")
    })?;
    if !crate::claude_code::has_credentials() {
        return Err(cli_error(&crate::claude_code::ClaudeCodeError::NotLoggedIn));
    }
    run_binary(&binary, prompt, timeout)
}

fn run_binary(
    binary: &std::path::Path,
    prompt: &str,
    timeout: Duration,
) -> Result<String, IntegrationError> {
    use crate::claude_code::ClaudeCodeError;
    use crate::cli_runner::RunError;

    let mut cmd = Command::new(binary);
    cmd.arg("--print");
    cmd.arg("--output-format");
    cmd.arg("text");
    cmd.arg("--permission-mode");
    cmd.arg("bypassPermissions");
    hide_console(&mut cmd);

    let out =
        crate::cli_runner::run(&mut cmd, prompt.as_bytes(), timeout).map_err(|e| match e {
            RunError::Timeout => cli_error(&ClaudeCodeError::Timeout),
            RunError::Spawn(e) => cli_error(&ClaudeCodeError::Spawn(e)),
        })?;
    let said = String::from_utf8_lossy(&out.stdout).to_string();
    // The exit code decides. Read as an answer, "You've hit your weekly
    // limit" was "no JSON" here (RUST-1J) and "connector not authorised" in
    // Settings, which sent the user to fix the wrong thing.
    if !out.status.success() {
        let code = out.status.code().unwrap_or(-1);
        return Err(cli_error(&crate::claude_code::failure(
            &said,
            code,
            crate::cli_runner::excerpt(&out.stderr),
        )));
    }
    Ok(said)
}

/// A CLI failure in the words the recap path already uses for it.
fn cli_error(e: &crate::claude_code::ClaudeCodeError) -> IntegrationError {
    IntegrationError::new(crate::claude_code::error_category(e), e.to_string())
}

/// Is the borrowed connector usable? One cheap turn that asks only for
/// tool NAMES, so it costs no calendar read and leaks nothing.
pub fn probe_connector() -> ConnectorStatus {
    if crate::claude_code::detect_binary().is_none() {
        return ConnectorStatus::unavailable("cli_missing");
    }
    if !crate::claude_code::has_credentials() {
        return ConnectorStatus::unavailable("not_logged_in");
    }
    let prompt = "List the exact names of the MCP tools you have available whose name \
contains \"calendar\" (case-insensitive). Answer with one name per line and nothing \
else. If you have none, answer exactly: NONE";
    status_from_probe(run_cli(prompt, Duration::from_secs(60)))
}

fn status_from_probe(answer: Result<String, IntegrationError>) -> ConnectorStatus {
    let raw = match answer {
        Ok(r) => r,
        Err(e) if matches!(e.kind, "rate_limit" | "not_logged_in") => {
            return ConnectorStatus::unavailable(e.kind)
        }
        Err(_) => return ConnectorStatus::unavailable("probe_failed"),
    };
    // A connector that is configured but unauthorised reports no tools at
    // all — that is the state the CLI was in before `/mcp` was run, and
    // it is indistinguishable from "not installed" except by this answer.
    // A tool name is one word with underscores; "I have no calendar tools"
    // is not a connection.
    let has_tool = raw
        .split_whitespace()
        .any(|w| w.contains('_') && w.to_ascii_lowercase().contains("calendar"));
    if has_tool {
        ConnectorStatus {
            available: true,
            reason: "ok".to_string(),
            providers: calendar_providers(&raw),
        }
    } else {
        ConnectorStatus::unavailable("connector_not_authorised")
    }
}

/// The calendars behind the tool names the probe listed, in the names a
/// user recognises. A calendar tool from a connector we do not know is
/// still a calendar: it shows as "another calendar" rather than vanishing.
fn calendar_providers(tool_names: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in tool_names.lines() {
        let l = line.trim().to_ascii_lowercase();
        if !l.contains("calendar") {
            continue;
        }
        let name = if l.contains("outlook") || l.contains("microsoft") || l.contains("m365") {
            "Microsoft 365"
        } else if l.contains("google") || l.contains("gcal") {
            "Google Calendar"
        } else {
            "another calendar"
        };
        if !out.iter().any(|n| n == name) {
            out.push(name.to_string());
        }
    }
    out
}

/// Fetch the events of `day_iso` (YYYY-MM-DD) as the connector sees them.
///
/// `tz_offset_mins` is the host's current offset from UTC, passed through
/// so the model resolves "that day" the way the user's calendar shows it
/// rather than the way the model's own clock would.
pub fn fetch_day(
    day_iso: &str,
    tz_offset_mins: i32,
    window: Option<(i64, i64)>,
) -> Result<Vec<CalendarEvent>, IntegrationError> {
    assert!(!day_iso.is_empty(), "day must not be empty");
    // Naming the recording's own window turns "enrich six events" into
    // "enrich one", which is the difference between a model that makes
    // the second call and one that quietly economises on it. The first
    // live run came back with a title and ZERO attendees for exactly
    // that reason, so the recap had nobody to name.
    let window_note = match window {
        Some((from, to)) => format!(
            "STEP 1 - list that day's events. I am only interested in the ones \
running anywhere near {}-{} local time, so you may leave out anything far \
from that window.\n\n",
            local_hhmm(from),
            local_hhmm(to)
        ),
        None => "STEP 1 - list that day's events.\n\n".to_string(),
    };
    let tz_note = if tz_offset_mins == 0 {
        String::new()
    } else {
        let sign = if tz_offset_mins > 0 { '+' } else { '-' };
        let abs = tz_offset_mins.abs();
        format!(
            " (my local time is UTC{sign}{:02}:{:02})",
            abs / 60,
            abs % 60
        )
    };
    let raw = run_cli(
        &fetch_prompt(day_iso, &tz_note, &window_note),
        Duration::from_secs(FETCH_TIMEOUT_SECS),
    )?;
    parse_events(&raw)
}

/// What the user decided for one meeting. Lives next to the audio as
/// `calendar.json`, like every other per-meeting artifact, so it travels
/// with the recording and survives the window being closed.
///
/// `dismissed` is not the same as "no event": it records that the user
/// was asked and said none of these. Without it the picker would come
/// back on every reopen, which is the same nagging loop the auto-record
/// nudge was fixed for.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assignment {
    #[serde(default)]
    pub event: Option<CalendarEvent>,
    #[serde(default)]
    pub dismissed: bool,
}

impl Assignment {
    /// Has the user answered for this meeting, either way?
    pub fn answered(&self) -> bool {
        self.dismissed || self.event.is_some()
    }
}

fn assignment_path(meeting_dir: &std::path::Path) -> std::path::PathBuf {
    meeting_dir.join("calendar.json")
}

fn candidates_path(meeting_dir: &std::path::Path) -> std::path::PathBuf {
    meeting_dir.join("calendar_candidates.json")
}

/// Park the ranked candidates next to the audio.
///
/// Without this the whole feature dies with the meeting window. The
/// window's lifecycle is decoupled from the recording on purpose — you
/// can close it and keep recording — so a lookup that only lives in that
/// window's memory is lost the moment it is closed, and the user is never
/// asked. Measured on 2026-09-23 23:46: the core found a candidate, the
/// window was shut, and nothing reached the user.
///
/// Parking them also means reopening the window costs a file read instead
/// of another 25-second round trip through the CLI.
pub fn save_candidates(
    meeting_dir: &std::path::Path,
    candidates: &[Candidate],
) -> Result<(), TranscribeError> {
    let json = serde_json::to_string(candidates)
        .map_err(|e| TranscribeError::Network(format!("calendar: serialise ({e})")))?;
    std::fs::write(candidates_path(meeting_dir), json)
        .map_err(|e| TranscribeError::Network(format!("calendar: write ({e})")))?;
    Ok(())
}

/// Candidates parked earlier, if any. Corrupt or missing reads as none.
pub fn load_candidates(meeting_dir: &std::path::Path) -> Vec<Candidate> {
    std::fs::read_to_string(candidates_path(meeting_dir))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

/// Drop the parked candidates once the question has been answered, so a
/// reopened meeting does not ask again about something already settled.
pub fn clear_candidates(meeting_dir: &std::path::Path) {
    let _ = std::fs::remove_file(candidates_path(meeting_dir));
}

/// Record the user's choice. `None` means "none of these".
pub fn save_assignment(
    meeting_dir: &std::path::Path,
    event: Option<&CalendarEvent>,
) -> Result<(), TranscribeError> {
    assert!(
        !meeting_dir.as_os_str().is_empty(),
        "meeting dir must not be empty"
    );
    let a = Assignment {
        event: event.cloned(),
        dismissed: event.is_none(),
    };
    let json = serde_json::to_string_pretty(&a)
        .map_err(|e| TranscribeError::Network(format!("calendar: serialise ({e})")))?;
    std::fs::write(assignment_path(meeting_dir), json)
        .map_err(|e| TranscribeError::Network(format!("calendar: write ({e})")))?;
    // Answered means answered: the parked candidates have no reader left,
    // and leaving them would make a reopened meeting offer a choice the
    // user already made.
    clear_candidates(meeting_dir);
    Ok(())
}

/// Read back the choice. `None` when the user has not been asked yet.
///
/// A corrupt file reads as "not asked" rather than as an error: the cost
/// of asking again is one row in a window, and the cost of failing the
/// meeting over a side artifact is the whole recap.
pub fn load_assignment(meeting_dir: &std::path::Path) -> Option<Assignment> {
    let raw = std::fs::read_to_string(assignment_path(meeting_dir)).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Open an interactive `claude` session so the user can run `/mcp` and
/// authorise the connector.
///
/// Dimmy cannot do this itself: the OAuth handshake needs a terminal the
/// user can answer, and the CLI keeps its own credential store that a
/// claude.ai authorisation does not reach (verified 2026-09-23 — the CLI
/// reported zero connector tools until `/mcp` had been run locally).
pub fn spawn_connector_setup() -> Result<(), TranscribeError> {
    let binary = crate::claude_code::detect_binary()
        .ok_or_else(|| TranscribeError::Network("calendar: claude CLI not installed".into()))?;

    #[cfg(target_os = "windows")]
    {
        let mut cmd = Command::new("cmd");
        cmd.arg("/c");
        cmd.arg("start");
        cmd.arg(""); // empty window title
        cmd.arg(&binary);
        cmd.arg("/mcp");
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::null());
        cmd.stderr(Stdio::null());
        cmd.spawn()
            .map_err(|e| TranscribeError::Network(format!("calendar: spawn ({e})")))?;
    }
    #[cfg(target_os = "macos")]
    {
        let command = format!("{} /mcp", binary.display());
        crate::run_in_new_terminal_window(&command, "claude-mcp")
            .map_err(|e| TranscribeError::Network(format!("calendar: spawn ({e})")))?;
    }
    #[cfg(target_os = "linux")]
    {
        // Same reasoning as claude_code::spawn_login: too many terminal
        // emulators to dispatch to one, so the user re-runs it themselves.
        let mut cmd = Command::new(&binary);
        cmd.arg("/mcp");
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::null());
        cmd.stderr(Stdio::null());
        cmd.spawn()
            .map_err(|e| TranscribeError::Network(format!("calendar: spawn ({e})")))?;
    }

    crate::log("[Calendar] connector setup session spawned");
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn providers_name_the_calendars_a_user_recognises() {
        let raw = "mcp__claude_ai_Microsoft_365__outlook_calendar_search
                   mcp__claude_ai_Google_Calendar__list_events_calendar
                   mcp__claude_ai_Microsoft_365__outlook_calendar_search
";
        assert_eq!(
            super::calendar_providers(raw),
            vec!["Microsoft 365".to_string(), "Google Calendar".to_string()]
        );
    }

    #[test]
    fn an_unknown_calendar_connector_still_counts() {
        assert_eq!(
            super::calendar_providers("mcp__fastmail__calendar_query"),
            vec!["another calendar".to_string()]
        );
        assert!(super::calendar_providers("NONE").is_empty());
    }

    #[test]
    fn status_without_providers_still_parses() {
        let s: super::ConnectorStatus =
            serde_json::from_str(r#"{"available":false,"reason":"disabled"}"#).unwrap();
        assert!(s.providers.is_empty());
    }

    use super::*;

    fn ev(id: &str, start: i64, end: i64) -> CalendarEvent {
        CalendarEvent {
            id: id.to_string(),
            title: format!("event {id}"),
            start_unix: start,
            end_unix: end,
            attendees: vec![],
            attendee_count: None,
            organizer: String::new(),
        }
    }

    const H: i64 = 3600;

    #[test]
    fn back_to_back_calls_do_not_overlap() {
        // An event that ends exactly when the recording begins is the
        // previous meeting, not this one.
        assert_eq!(overlap_minutes(10 * H, 11 * H, 9 * H, 10 * H), 0);
        assert_eq!(overlap_minutes(10 * H, 11 * H, 11 * H, 12 * H), 0);
    }

    #[test]
    fn overlap_is_the_shared_span() {
        // Recording 14:02-14:34 against an invite for 14:00-14:30: the
        // measured case from the 2026-09-23 tenant test, which the CLI
        // answered with 28 minutes.
        let rec_start = 14 * H + 2 * 60;
        let rec_end = 14 * H + 34 * 60;
        assert_eq!(
            overlap_minutes(rec_start, rec_end, 14 * H, 14 * H + 30 * 60),
            28
        );
        assert_eq!(
            overlap_minutes(rec_start, rec_end, 14 * H + 30 * 60, 15 * H),
            4
        );
    }

    #[test]
    fn the_real_meeting_outranks_the_one_it_grazes() {
        let rec_start = 14 * H + 2 * 60;
        let rec_end = 14 * H + 34 * 60;
        let events = vec![
            ev("next", 14 * H + 30 * 60, 15 * H),
            ev("this", 14 * H, 14 * H + 30 * 60),
        ];
        let ranked = rank_candidates(rec_start, rec_end, &events);
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].event.id, "this");
        assert_eq!(ranked[0].overlap_mins, 28);
    }

    #[test]
    fn a_standup_inside_a_long_recording_beats_the_all_day_block() {
        // Ranking on raw minutes would hand a 15-minute stand-up to the
        // all-day block it sits inside, which is never the answer.
        let rec_start = 9 * H;
        let rec_end = 9 * H + 15 * 60;
        let events = vec![
            ev("allday", 0, 24 * H),
            ev("standup", 9 * H, 9 * H + 15 * 60),
        ];
        let ranked = rank_candidates(rec_start, rec_end, &events);
        assert_eq!(ranked[0].event.id, "standup");
        assert_eq!(ranked[0].coverage_pct, 100);
    }

    #[test]
    fn events_that_do_not_touch_the_recording_are_dropped() {
        let events = vec![ev("morning", 9 * H, 10 * H), ev("evening", 18 * H, 19 * H)];
        let ranked = rank_candidates(14 * H, 15 * H, &events);
        assert!(ranked.is_empty());
    }

    #[test]
    fn a_recording_with_no_events_ranks_nothing() {
        assert!(rank_candidates(14 * H, 15 * H, &[]).is_empty());
    }

    #[test]
    fn attendee_display_prefers_the_name_then_the_local_part() {
        let named = Attendee {
            name: "Anna Rossi".into(),
            email: "a.rossi@example.com".into(),
        };
        assert_eq!(named.display(), "Anna Rossi");
        let bare = Attendee {
            name: String::new(),
            email: "m.bianchi@example.com".into(),
        };
        // The full address never reaches a prompt.
        assert_eq!(bare.display(), "m.bianchi");
        let empty = Attendee {
            name: String::new(),
            email: String::new(),
        };
        assert_eq!(empty.display(), "");
    }

    #[test]
    fn the_roster_never_claims_who_spoke() {
        let mut e = ev("x", 0, H);
        e.attendees = vec![
            Attendee {
                name: "Anna Rossi".into(),
                email: "a@example.com".into(),
            },
            Attendee {
                name: String::new(),
                email: "m.bianchi@example.com".into(),
            },
        ];
        let line = roster_for_prompt(&e);
        assert!(line.contains("Anna Rossi"));
        assert!(line.contains("m.bianchi"));
        // The invite is evidence of invitation, never of attendance.
        assert!(line.contains("do not assume all of them spoke"));
        assert!(!line.contains("a@example.com"));
    }

    #[test]
    fn a_withheld_roster_still_leaves_a_usable_event() {
        // The organisation's policy forbade handing out employees' names
        // and addresses, the CLI complied, and the first version threw the
        // whole lookup away with them — so the user got no event, no row
        // and no notification for a meeting we had correctly identified.
        // A head count is not personal data and keeps the feature alive.
        let raw = r#"{"ok":true,"events":[{"id":"a","title":"Meeting",
            "start_unix":100,"end_unix":200,"attendee_count":10,
            "attendees":[],"organizer":""}]}"#;
        let events = parse_events(raw).expect("parses");
        assert_eq!(events.len(), 1, "a withheld roster is not a failure");
        assert_eq!(events[0].invited_count(), 10);
        // No names means no roster line: we will not invent one from a count.
        assert_eq!(roster_for_prompt(&events[0]), "");
    }

    #[test]
    fn a_named_roster_is_counted_from_the_names_themselves() {
        let mut e = ev("x", 0, H);
        e.attendee_count = Some(99); // stale or wrong: the list is the truth
        e.attendees = vec![
            Attendee {
                name: "Anna Rossi".into(),
                email: "a@example.com".into(),
            },
            Attendee {
                name: "Marco Bianchi".into(),
                email: "m@example.com".into(),
            },
        ];
        assert_eq!(e.invited_count(), 2);
    }

    #[test]
    fn an_event_with_nobody_in_it_produces_no_roster_line() {
        assert_eq!(roster_for_prompt(&ev("x", 0, H)), "");
    }

    #[test]
    fn json_is_recovered_from_a_fenced_or_chatty_answer() {
        let bare = r#"{"ok":true,"events":[]}"#;
        assert_eq!(extract_json(bare), Some(bare));
        let fenced = "Ecco il risultato:\n```json\n{\"ok\":true,\"events\":[]}\n```\n";
        assert_eq!(extract_json(fenced), Some(r#"{"ok":true,"events":[]}"#));
        assert_eq!(extract_json("nessun oggetto qui"), None);
    }

    #[test]
    fn a_brace_inside_a_title_does_not_end_the_object() {
        let raw = r#"{"ok":true,"events":[{"id":"a","title":"sprint }{ review","start_unix":100,"end_unix":200,"attendees":[],"organizer":""}]}"#;
        let events = parse_events(raw).expect("parses");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].title, "sprint }{ review");
    }

    #[test]
    fn a_refusal_is_an_error_not_an_empty_day() {
        // The difference matters: an empty day means "you had nothing on",
        // a refusal means "we could not look", and the host says something
        // different for each.
        let raw = r#"{"ok":false,"error":"connector not authorised"}"#;
        let err = parse_events(raw).unwrap_err().to_string();
        assert!(err.contains("not authorised"), "got {err}");
    }

    /// RUST-1J: the prompt said "or it returns nothing" under `ok:false`, so
    /// a free day came back as a failure that quoted the neighbouring events.
    #[test]
    fn a_free_day_is_asked_for_as_an_answer_not_as_a_failure() {
        let p = fetch_prompt("2026-12-11", "", "");
        assert!(p.contains(r#"{"ok":true,"events":[]}"#), "{p}");
        assert!(!p.contains("or it returns nothing"), "{p}");
    }

    /// A model that quotes the calendar in its reason (seen in RUST-1J), or
    /// in a value serde rejects, must not get it into the error.
    #[test]
    fn an_answer_never_travels_in_the_error() {
        for (raw, kind) in [
            (
                r#"{"ok":false,"error":"No events; the nearest is Rossi 12:00-12:30"}"#,
                "connector_failed",
            ),
            (
                r#"{"ok":false,"error":"Rossi has not authorized the connector"}"#,
                "connector_not_authorised",
            ),
            (r#"{"ok":true,"events":"Rossi 12:00"}"#, "bad_json"),
            ("Rossi at 12:00", "no_json"),
        ] {
            let err = parse_events(raw).unwrap_err();
            assert_eq!(err.kind, kind, "{raw}");
            assert!(!err.message.contains("Rossi"), "{}", err.message);
            assert!(!err.message.contains("12:00"), "{}", err.message);
        }
    }

    /// RUST-1J: all four "no JSON" answers on the one machine we could read
    /// were the CLI saying the plan's allowance was spent.
    #[cfg(unix)]
    #[test]
    fn a_spent_subscription_is_not_an_answer() {
        let cli = crate::claude_code::tests::fake_cli(
            "cal-limit",
            "You've hit your 5-hour limit · resets 2:50pm (Europe/Rome)\n",
            1,
        );
        let err = run_binary(&cli, "p", Duration::from_secs(20)).unwrap_err();
        assert_eq!(err.kind, "rate_limit");
        // Settings used to answer this with "authorise the connector".
        assert_eq!(status_from_probe(Err(err)).reason, "rate_limit");
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_cli_is_a_failure_even_when_it_prints_json() {
        let cli = crate::claude_code::tests::fake_cli("cal-exit", "{\"ok\":true}", 1);
        let err = run_binary(&cli, "p", Duration::from_secs(20)).unwrap_err();
        assert_eq!(err.kind, "exit_nonzero");

        let cli = crate::claude_code::tests::fake_cli("cal-ok", "{\"ok\":true}", 0);
        let said = run_binary(&cli, "p", Duration::from_secs(20)).expect("exit 0 is an answer");
        assert_eq!(said, "{\"ok\":true}");
    }

    #[test]
    fn a_sentence_about_calendars_is_not_a_connection() {
        let s = |a: &str| status_from_probe(Ok(a.to_string()));
        assert_eq!(
            s("I don't have any MCP tools whose name contains \"calendar\".").reason,
            "connector_not_authorised"
        );
        assert_eq!(s("NONE").reason, "connector_not_authorised");
        let ok = s("mcp__claude_ai_Google_Calendar__list_events");
        assert!(ok.available);
        assert_eq!(ok.providers, vec!["Google Calendar".to_string()]);
    }

    #[test]
    fn an_empty_day_is_a_success() {
        let events = parse_events(r#"{"ok":true,"events":[]}"#).expect("parses");
        assert!(events.is_empty());
    }

    #[test]
    fn events_with_an_impossible_span_are_discarded() {
        let raw = r#"{"ok":true,"events":[
            {"id":"good","title":"t","start_unix":100,"end_unix":200,"attendees":[],"organizer":""},
            {"id":"backwards","title":"t","start_unix":300,"end_unix":100,"attendees":[],"organizer":""},
            {"id":"nostart","title":"t","start_unix":0,"end_unix":100,"attendees":[],"organizer":""}
        ]}"#;
        let events = parse_events(raw).expect("parses");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].id, "good");
    }

    #[test]
    fn the_day_asked_for_is_the_users_day_not_the_utc_one() {
        // 2026-09-23 01:30 in Rome (UTC+2) is 2026-09-22 23:30 UTC. Asking
        // the connector for the UTC day would come back empty, which reads
        // as "you had nothing on" rather than as a mistake.
        let (day, offset) = local_day_and_offset(1790120_000);
        assert_eq!(day.len(), 10, "YYYY-MM-DD");
        assert!(day.starts_with("20"), "got {day}");
        // The offset must be a whole number of minutes within a real range.
        assert!(
            (-14 * 60..=14 * 60).contains(&offset),
            "impossible offset {offset}"
        );
    }

    #[test]
    fn a_recording_in_progress_offers_the_invite_it_is_inside() {
        // The bug this exists for: mid-call there is no end time, so the
        // shared span is one instant and the overlap ranking returns
        // nothing at all. The user would see an empty picker during the
        // exact moment the picker is for.
        let now = 14 * H + 2 * 60;
        let events = vec![
            ev("earlier", 9 * H, 10 * H),
            ev("now", 14 * H, 14 * H + 30 * 60),
            ev("soon", 14 * H + 10 * 60, 14 * H + 40 * 60),
            ev("tonight", 20 * H, 21 * H),
        ];
        let ranked = rank_in_progress(now, &events);
        assert_eq!(ranked.len(), 2, "only current + nearby");
        assert_eq!(ranked[0].event.id, "now");
        assert_eq!(ranked[0].match_kind, "current");
        assert_eq!(ranked[1].event.id, "soon");
        assert_eq!(ranked[1].match_kind, "nearby");
    }

    #[test]
    fn the_shortest_invite_wins_when_two_contain_this_moment() {
        // The all-day block contains every moment; the half-hour invite
        // is the meeting you are actually in.
        let now = 14 * H + 2 * 60;
        let events = vec![
            ev("allday", 0, 24 * H),
            ev("real", 14 * H, 14 * H + 30 * 60),
        ];
        let ranked = rank_in_progress(now, &events);
        assert_eq!(ranked[0].event.id, "real");
    }

    #[test]
    fn the_dispatcher_picks_the_question_that_can_be_answered() {
        let started = 14 * H + 2 * 60;
        let events = vec![ev("this", 14 * H, 14 * H + 30 * 60)];
        // Finished: judged on the span they shared.
        let done = rank_for_meeting(started, Some(14 * H + 34 * 60), 0, &events);
        assert_eq!(done[0].match_kind, "overlap");
        assert_eq!(done[0].overlap_mins, 28);
        // Still recording: judged on where the clock is now.
        let live = rank_for_meeting(started, None, started, &events);
        assert_eq!(live[0].match_kind, "current");
        // A malformed end (before the start) must not be trusted as a span.
        let bad = rank_for_meeting(started, Some(started - 600), started, &events);
        assert_eq!(bad[0].match_kind, "current");
    }

    #[test]
    fn none_of_these_is_remembered_and_is_not_the_same_as_unanswered() {
        let dir = std::env::temp_dir().join(format!("dimmy-cal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");

        // Never asked.
        let _ = std::fs::remove_file(dir.join("calendar.json"));
        assert!(load_assignment(&dir).is_none());

        // Asked, answered "none of these": answered, but no event. Without
        // this distinction the picker reappears on every reopen.
        save_assignment(&dir, None).expect("saves");
        let a = load_assignment(&dir).expect("loads");
        assert!(a.answered());
        assert!(a.dismissed);
        assert!(a.event.is_none());

        // Asked, answered with an event.
        let mut e = ev("evt", 0, H);
        e.attendees = vec![Attendee {
            name: "Anna Rossi".into(),
            email: "a@example.com".into(),
        }];
        save_assignment(&dir, Some(&e)).expect("saves");
        let a = load_assignment(&dir).expect("loads");
        assert!(a.answered());
        assert!(!a.dismissed);
        assert_eq!(a.event.expect("event").id, "evt");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn candidates_outlive_the_window_that_asked_for_them() {
        // The meeting window can be closed while the recording continues,
        // so a lookup that lives only in its memory is lost and the user
        // is never asked. Measured 2026-09-23 23:46: the core found a
        // candidate, the window was shut, nothing reached anyone.
        let dir = std::env::temp_dir().join(format!("dimmy-cal-park-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let _ = std::fs::remove_file(dir.join("calendar_candidates.json"));
        assert!(load_candidates(&dir).is_empty(), "nothing parked yet");

        let ranked = rank_candidates(
            14 * H + 2 * 60,
            14 * H + 34 * 60,
            &[ev("this", 14 * H, 14 * H + 30 * 60)],
        );
        save_candidates(&dir, &ranked).expect("parks");
        let back = load_candidates(&dir);
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].event.id, "this");
        assert_eq!(back[0].overlap_mins, 28);

        // Answering clears them: a reopened meeting must not offer a
        // choice that has already been made.
        save_assignment(&dir, Some(&ranked[0].event)).expect("saves");
        assert!(load_candidates(&dir).is_empty(), "cleared on answer");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_assignment_reads_as_unanswered_not_as_a_failure() {
        let dir = std::env::temp_dir().join(format!("dimmy-cal-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        std::fs::write(dir.join("calendar.json"), "{ not json").expect("writes");
        assert!(load_assignment(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prose_instead_of_json_is_a_failure_not_a_silent_empty() {
        let err = parse_events("Non riesco a leggere il calendario.").unwrap_err();
        assert_eq!(err.kind, "no_json");
    }
}
