//! Request / response / stream bodies carried inside [`crate::Frame`].
//!
//! Request body:  `{"method": "pane.new", "params": {...}}`
//! Reply body:    `{"result": ...}` or `{"error": {"code": "...", "message": "..."}}`
//! Stream body (server → attached client): `{"stream": "screen" | "exit" | "role", ...}`

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "method", content = "params")]
pub enum Request {
    /// Explicit Codex hook identity, accepted only from a descendant of the pane process.
    #[serde(rename = "pane.session")]
    ReportSession {
        pane: String,
        session_id: String,
        reporter_pid: u32,
    },
    /// Background work (subagents, background shells, …) an agent's hook reports for its pane.
    /// Accepted only from a descendant of the pane process (Codex: a dedicated `--no-daemon`
    /// client as for `pane.session`). Replies `{"tasks": <count now>}`.
    #[serde(rename = "pane.background")]
    PaneBackground(PaneBackground),
    #[serde(rename = "task.add")]
    TaskAdd {
        target: String,
        text: String,
        created_by: String,
        after: Option<i64>,
        /// The target workspace sleeps: wake it (only on this request; never by itself).
        #[serde(default)]
        wake: bool,
    },
    #[serde(rename = "task.list")]
    TaskList {
        #[serde(default)]
        all: bool,
    },
    #[serde(rename = "task.cancel")]
    TaskCancel { id: i64 },
    #[serde(rename = "task.done")]
    TaskDone {
        id: Option<i64>,
        pane: Option<String>,
    },
    #[serde(rename = "ping")]
    Ping {},
    #[serde(rename = "pane.new")]
    NewPane(NewPane),
    #[serde(rename = "pane.list")]
    ListPanes {},
    #[serde(rename = "pane.read")]
    Read(ReadPane),
    #[serde(rename = "pane.send")]
    Send(SendPane),
    #[serde(rename = "pane.kill")]
    Kill { pane: String },
    /// Turns the connection into an attach stream (see [`Stream`]).
    #[serde(rename = "pane.attach")]
    Attach(AttachPane),
    /// Attach stream only: raw keyboard bytes (base64) for the pane.
    #[serde(rename = "input")]
    Input { data_b64: String },
    /// Attach stream only: the client terminal changed size.
    #[serde(rename = "resize")]
    Resize { rows: u16, cols: u16 },
    /// Attach stream only: become the controlling client.
    #[serde(rename = "takeover")]
    Takeover {},
    /// Attach stream only: ask for a full snapshot.
    #[serde(rename = "resnapshot")]
    Resnapshot {},
    /// Stop orchd (every pane dies). With `restart`, the layout is saved and the next orchd
    /// recreates it (fresh panes in the same folders; agents continue their conversation).
    /// Auto-continue after a usage-limit reset for one pane: set it (`on`) and/or read it.
    #[serde(rename = "pane.auto_continue")]
    AutoContinue {
        pane: String,
        #[serde(default)]
        on: Option<bool>,
    },
    #[serde(rename = "daemon.stop")]
    StopDaemon {
        #[serde(default)]
        restart: bool,
    },

    // ---- agent bus (phase 2) ----
    /// Register (or re-identify) an agent; the server picks/returns its name.
    #[serde(rename = "agent.register")]
    RegisterAgent(RegisterAgent),
    #[serde(rename = "agent.status")]
    SetStatus {
        name: String,
        status: String,
        #[serde(default)]
        text: Option<String>,
    },
    #[serde(rename = "agent.list")]
    ListAgents {},
    #[serde(rename = "msg.send")]
    SendMessage(SendMessage),
    /// Unread messages for `name`, waiting up to `wait_ms`. Does NOT consume them: send
    /// `msg.ack` with the ids you actually delivered (a dropped reply then loses nothing).
    #[serde(rename = "msg.inbox")]
    Inbox {
        name: String,
        #[serde(default)]
        wait_ms: Option<u64>,
        /// Receipts from previously flushed replies. Apply before reading, even if their
        /// standalone msg.ack is still in flight. Never include the current reply's ids.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        delivered: Vec<i64>,
    },
    #[serde(rename = "msg.ack")]
    Ack { name: String, ids: Vec<i64> },
    /// Timeline rows after `after`; `follow` turns the connection into a stream.
    #[serde(rename = "msg.log")]
    Log {
        #[serde(default)]
        after: Option<i64>,
        #[serde(default)]
        limit: Option<usize>,
        #[serde(default)]
        follow: bool,
    },
    #[serde(rename = "ask.create")]
    Ask {
        from: String,
        text: String,
        #[serde(default)]
        options: Vec<String>,
    },
    /// Wait up to `wait_ms` for question `id` to be answered; returns the question either way.
    #[serde(rename = "ask.wait")]
    AskWait {
        id: i64,
        #[serde(default)]
        wait_ms: Option<u64>,
    },
    /// First answer wins; later answers get `won: false` and the existing answer.
    #[serde(rename = "ask.answer")]
    Answer { id: i64, answer: String, by: String },
    /// Dismiss an open question without manufacturing a human answer.
    #[serde(rename = "ask.close")]
    CloseQuestion { id: i64 },
    #[serde(rename = "ask.list")]
    ListQuestions {
        #[serde(default)]
        all: bool,
    },

    // ---- workspaces / TUI (phase 3) ----
    /// The layout: workspaces → tabs → split tree.
    #[serde(rename = "ui.get")]
    UiGet {},
    /// Change the layout (atomic on the server); replies `{session, pane?}`.
    #[serde(rename = "ui.op")]
    Ui(UiOp),
    /// Turns the connection into an event stream: first a `snapshot`, then `event`s.
    #[serde(rename = "events.subscribe")]
    Subscribe {},
}

/// How to start a program in a new pane.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Spawn {
    /// Empty = login shell.
    #[serde(default)]
    pub argv: Vec<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: Option<Vec<(String, String)>>,
    #[serde(default)]
    pub rows: Option<u16>,
    #[serde(default)]
    pub cols: Option<u16>,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum UiOp {
    NewWorkspace {
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        spawn: Spawn,
    },
    NewTab {
        workspace: String,
        #[serde(default)]
        spawn: Spawn,
    },
    Split {
        pane: String,
        dir: crate::layout::Dir,
        #[serde(default)]
        spawn: Spawn,
    },
    /// Kill the pane's program (if still running) and remove it from the layout.
    ClosePane {
        pane: String,
    },
    /// Kill every pane of one tab and remove the tab (the workspace goes with its last tab).
    CloseTab {
        workspace: String,
        index: usize,
        /// The tab's id: when given, it decides (and a vanished tab is an error), so a tab
        /// closed meanwhile by another client can't shift the index onto the wrong one.
        #[serde(default)]
        tab: Option<String>,
    },
    /// Kill every pane of a workspace and remove it.
    CloseWorkspace {
        workspace: String,
    },
    Focus {
        pane: String,
    },
    SelectTab {
        workspace: String,
        index: usize,
    },
    RenameWorkspace {
        workspace: String,
        label: String,
    },
    RenameTab {
        workspace: String,
        index: usize,
        #[serde(default)]
        tab: Option<String>,
        label: String,
    },
    Resize {
        pane: String,
        dir: crate::layout::Dir,
        delta: f32,
    },
    ToggleZoom {
        pane: String,
    },
    /// Focus a pane and bring its workspace on screen in every open TUI (phone / CLI).
    Raise {
        pane: String,
    },
    /// Put a workspace to sleep: its layout and how to resume each agent are kept, then its
    /// programs end. Refused (`ws_busy`) while something in it is busy, unless `force`.
    /// `dry_run` only reports the plan. Replies `{session, plan, slept}`.
    SleepWorkspace {
        workspace: String,
        #[serde(default)]
        force: bool,
        #[serde(default)]
        dry_run: bool,
    },
    /// Bring a sleeping workspace back: the layout is recreated, agents resume.
    /// Replies `{session, workspace, panes, failed}`.
    /// All or nothing: if a pane can't be started, none is and the sleeper stays as it was.
    WakeWorkspace {
        workspace: String,
    },
}

/// What putting a workspace to sleep would do: `blockers` refuse it unless forced (work that
/// would be interrupted or lost), `notes` say how each pane comes back.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SleepPlan {
    pub workspace: String,
    pub label: String,
    #[serde(default)]
    pub blockers: Vec<String>,
    #[serde(default)]
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Tasks {
        tasks: Vec<TaskRow>,
    },
    /// Panes were created, exited, changed status or title: the full list is cheap.
    Panes {
        panes: Vec<PaneInfo>,
    },
    Session {
        session: crate::layout::Session,
    },
    /// The complete current lists (authoritative; never applied as deltas).
    Agents {
        agents: Vec<AgentRow>,
    },
    Questions {
        questions: Vec<QuestionRow>,
    },
    Message {
        message: MessageRow,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    #[serde(default)]
    pub tasks: Vec<TaskRow>,
    pub session: crate::layout::Session,
    pub panes: Vec<PaneInfo>,
    pub agents: Vec<AgentRow>,
    pub questions: Vec<QuestionRow>,
    pub messages: Vec<MessageRow>,
}

/// The human's name on the bus ("me" / "human" are accepted as aliases).
pub const HUMAN: &str = "murat";

pub fn normalize_name(name: &str) -> String {
    match name.trim() {
        "me" | "human" | "user" | "Murat" => HUMAN.to_string(),
        other => other.to_string(),
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RegisterAgent {
    /// "claude", "codex", "shell", …
    pub kind: String,
    /// "orch:p3" or "herdr:w1C:p1"
    #[serde(default)]
    pub pane: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    /// Explicit name ($ORCH_AGENT) — otherwise derived from cwd + kind.
    #[serde(default)]
    pub name: Option<String>,
    /// Stable id of this agent process/session (used when there is no pane).
    #[serde(default)]
    pub instance: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SendMessage {
    pub from: String,
    /// Agent name, "murat", or "all".
    pub to: String,
    pub text: String,
    #[serde(default)]
    pub thread: Option<String>,
    /// The addressed agent's workspace sleeps: wake it. Refused for "all".
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub wake: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MessageRow {
    pub id: i64,
    pub ts_ms: i64,
    pub from: String,
    pub to: String,
    /// "msg", "ask", "answer", "status", "event"
    pub kind: String,
    pub text: String,
    pub thread: Option<String>,
    pub question: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuestionRow {
    pub id: i64,
    pub ts_ms: i64,
    pub from: String,
    pub text: String,
    pub options: Vec<String>,
    /// "open" or "answered"
    pub state: String,
    pub answer: Option<String>,
    pub answered_by: Option<String>,
    pub answered_ts_ms: Option<i64>,
}

/// One piece of background work an agent reported as running (`pane.background`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundTask {
    /// The agent's own id for it (Claude: the subagent's `agent_id` or the shell's task id).
    pub id: String,
    /// "subagent", "shell", "monitor", "workflow", "teammate", … ("other" when unknown).
    #[serde(default)]
    pub kind: String,
    /// What it is, one short line: the subagent type, the command or the description.
    #[serde(default)]
    pub label: String,
    /// When orchd first heard of it (unix ms). Set by orchd; a reporter's value is ignored.
    #[serde(default)]
    pub since_ms: i64,
}

/// `pane.background`: `pane` as `orch:pN` or `pN`; `agent` is the reporting hook's kind.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaneBackground {
    pub pane: String,
    /// Kept for compatibility; orchd uses the connecting process (its socket peer) instead.
    pub reporter_pid: u32,
    #[serde(default)]
    pub agent: String,
    /// The hook payload's `session_id`: entries belong to it ("" = no session).
    #[serde(default)]
    pub session: String,
    /// When the hook started (unix ms, its own clock): newer information wins. Missing = when
    /// orchd received it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_ms: Option<i64>,
    #[serde(flatten)]
    pub op: BackgroundOp,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum BackgroundOp {
    /// Replace the session's set (a snapshot such as Claude's `background_tasks`); `ended`:
    /// this subagent ended (SubagentStop), applied in the same step.
    Set {
        tasks: Vec<BackgroundTask>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ended: Option<String>,
    },
    Start {
        task: BackgroundTask,
    },
    End {
        id: String,
    },
    Clear {},
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentRow {
    pub name: String,
    pub kind: String,
    pub pane: Option<String>,
    pub cwd: Option<String>,
    /// "working", "idle", "blocked", "done", "unknown"
    pub status: String,
    pub status_text: Option<String>,
    pub last_seen_ms: i64,
    /// Background work its pane reported (`pane.background`), filled by `agent.list`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub background: Vec<BackgroundTask>,
    /// More than `background` lists (see `PaneInfo::background_overflow`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub background_overflow: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NewPane {
    #[serde(default)]
    pub name: Option<String>,
    /// Empty = the user's login shell.
    #[serde(default)]
    pub argv: Vec<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    /// Full environment for the child; `None` = orchd's environment.
    #[serde(default)]
    pub env: Option<Vec<(String, String)>>,
    #[serde(default)]
    pub rows: Option<u16>,
    #[serde(default)]
    pub cols: Option<u16>,
}

/// Glyphs agents blink or spin at the start of a line while they wait (Claude Code pulses the
/// bullet of a pending tool line about once a second; spinners cycle).
fn is_pulse_glyph(c: char) -> bool {
    matches!(
        c,
        '●' | '○' | '◉' | '◯' | '⏺' | '✻' | '✽' | '✶' | '✳' | '✢' | '·' | '∗'
    ) || ('\u{2800}'..='\u{28ff}').contains(&c) // braille spinners
}

/// A spinner status line such as "Mustering… (11s · ↓ 557 tokens)": "(<n>s|m|h" up to a
/// closing ")" at the end. Its counter changes every second.
fn is_spinner_status(line: &str) -> bool {
    let Some(open) = line.rfind('(') else {
        return false;
    };
    if !line.ends_with(')') || !line[..open].trim_end().ends_with('…') {
        return false;
    }
    let inner = &line[open + 1..];
    let digits = inner.chars().take_while(char::is_ascii_digit).count();
    digits > 0 && matches!(inner[digits..].chars().next(), Some('s' | 'm' | 'h'))
}

/// Preserve content and indentation; canonicalize pulse glyphs and omit recognizable
/// animated status lines. Only for identity
/// (is this still the same dialog?), never shown.
pub fn hash_normalize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let l = line.trim_end();
        let body = l.trim_start();
        let indent = &l[..l.len() - body.len()];
        let mut body = body;
        if let Some(c) = body.chars().next() {
            if is_pulse_glyph(c) {
                body = body[c.len_utf8()..].trim_start();
                if is_spinner_status(body) {
                    continue;
                }
                out.push_str(indent);
                out.push_str("● ");
                out.push_str(body);
                out.push('\n');
                continue;
            }
        }
        out.push_str(l);
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod hash_tests {
    use super::*;

    #[test]
    fn meaningful_dialog_changes_are_not_erased() {
        for (a, b) in [
            ("Delete backups (1h)", "Delete production (1h)"),
            ("if ok:\n    delete()", "if ok:\ndelete()"),
            ("*secret", "secret"),
            ("a\n\nb", "a\nb"),
        ] {
            assert_ne!(text_hash(a), text_hash(b));
        }
        assert_eq!(
            text_hash(" ● Bash(ls)\n ✻ Thinking… (1s · 2 tokens)\nYes?"),
            text_hash(" ○ Bash(ls)\n ✽ Thinking… (2s · 4 tokens)\nYes?")
        );
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadSource {
    /// Only what is on screen now.
    Visible,
    /// Scrollback + screen, last `lines` lines.
    #[default]
    Recent,
    /// Scrollback + screen, joining soft wraps; `lines` counts logical lines.
    RecentUnwrapped,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReadPane {
    pub pane: String,
    #[serde(default)]
    pub lines: Option<usize>,
    #[serde(default)]
    pub source: ReadSource,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SendPane {
    pub pane: String,
    #[serde(default)]
    pub text: String,
    /// Press Enter (CR) after the text, after a short pause so TUIs don't treat it as paste.
    #[serde(default)]
    pub enter: bool,
    /// Conditional send (answering a dialog): only if the pane's recent text still has this
    /// `hash` (from `pane.read`), checked and sent atomically; and each screen state is
    /// answered once, so a second client's answer to the same dialog is refused.
    #[serde(default)]
    pub expect: Option<String>,
    /// Lines the `expect` hash covers (as in the read that produced it; default 60).
    #[serde(default)]
    pub expect_lines: Option<usize>,
}

/// The hash `pane.read` reports and `pane.send` `expect` checks (FNV-1a 64, hex), over the
/// [`hash_normalize`]d text: a dialog that waits keeps one hash although agents animate around it.
pub fn text_hash(text: &str) -> String {
    let text = hash_normalize(text);
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachMode {
    /// Controller if nobody controls the pane, observer otherwise.
    #[default]
    Auto,
    /// Take control (the previous controller becomes an observer).
    Control,
    /// Watch only: no input, no resize of the pane.
    Observe,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttachPane {
    pub pane: String,
    #[serde(default)]
    pub mode: AttachMode,
    pub rows: u16,
    pub cols: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneState {
    Running,
    Exited,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaneInfo {
    pub id: String,
    pub name: Option<String>,
    pub argv: Vec<String>,
    pub cwd: String,
    pub pid: Option<u32>,
    pub state: PaneState,
    pub exit_code: Option<u32>,
    pub rows: u16,
    pub cols: u16,
    pub clients: usize,
    pub title: String,
    pub created_unix: u64,
    /// "claude" / "codex" when the pane runs a known agent.
    #[serde(default)]
    pub agent: Option<String>,
    /// From the screen: "working", "blocked", "idle", "done", "limited" (agents only).
    #[serde(default)]
    pub agent_status: Option<String>,
    /// While `limited`: when the limit resets (unix seconds, if the screen says).
    #[serde(default)]
    pub limit_reset: Option<i64>,
    /// orchd types "continue" into this pane after a limit reset (default on).
    #[serde(default = "yes")]
    pub auto_continue: bool,
    /// Background work the agent reported as still running (subagents, background shells, …),
    /// oldest first. Its own fact next to `agent_status`: an "idle" agent can have some.
    #[serde(default)]
    pub background: Vec<BackgroundTask>,
    /// More background work runs than `background` lists (orchd's bound was reached); blocks
    /// a sleep like a listed task.
    #[serde(default)]
    pub background_overflow: bool,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Controller,
    Observer,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "stream", rename_all = "snake_case")]
pub enum Stream {
    /// Terminal bytes that turn the client's view from revision `base` into `rev`.
    /// `full = true` means "clear and redraw" (base is then 0). A client whose own
    /// revision differs from `base` must send `resnapshot`.
    Screen {
        gen: u64,
        rows: u16,
        cols: u16,
        base: u64,
        rev: u64,
        full: bool,
        data: String,
        /// The program is on the alternate screen (less, vim, …): a viewer turns the wheel
        /// into arrow keys there instead of scrolling back. Not part of `data`, so a plain
        /// terminal client is not switched to its own alternate screen.
        #[serde(default)]
        alt: bool,
    },
    /// The client's role changed (attach, takeover by another client).
    Role { role: Role },
    /// The pane's process exited; the stream ends.
    Exit { code: Option<u32> },
    /// `msg.log` with `follow`: one new timeline row.
    Timeline { row: MessageRow },
    /// `events.subscribe`: initial state.
    Snapshot { snapshot: Box<Snapshot> },
    /// `events.subscribe`: a change.
    Event { event: Box<Event> },
}

/// The pane's id or its name.
pub fn pane_matches(info: &PaneInfo, key: &str) -> bool {
    info.id == key || info.name.as_deref() == Some(key)
}

/// Durable task queue entry. Target is a workspace label, optionally `label@tab-id`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskRow {
    pub id: i64,
    pub target: String,
    pub text: String,
    pub state: String,
    pub created_by: String,
    pub created_ms: i64,
    pub started_ms: Option<i64>,
    pub finished_ms: Option<i64>,
    pub pane: Option<String>,
    pub after: Option<i64>,
    pub error: Option<String>,
    pub saw_working: bool,
}

#[cfg(test)]
mod background_wire_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pane_background_is_flat_on_the_wire() {
        let req = Request::PaneBackground(PaneBackground {
            pane: "orch:p3".into(),
            reporter_pid: 42,
            agent: "claude".into(),
            session: "s1".into(),
            at_ms: Some(7),
            op: BackgroundOp::End { id: "a1".into() },
        });
        let v = serde_json::to_value(&req).unwrap();
        assert_eq!(
            v,
            json!({"method":"pane.background","params":{"pane":"orch:p3","reporter_pid":42,
                "agent":"claude","session":"s1","at_ms":7,"op":"end","id":"a1"}})
        );
        assert_eq!(serde_json::from_value::<Request>(v).unwrap(), req);
        let set: Request = serde_json::from_value(json!({"method":"pane.background","params":{
            "pane":"p3","reporter_pid":1,"op":"set","tasks":[{"id":"x"}]}}))
        .unwrap();
        let Request::PaneBackground(b) = set else {
            panic!()
        };
        assert_eq!(b.agent, "");
        assert_eq!(b.session, "");
        assert_eq!(b.at_ms, None);
        assert_eq!(
            b.op,
            BackgroundOp::Set {
                tasks: vec![BackgroundTask {
                    id: "x".into(),
                    ..Default::default()
                }],
                ended: None,
            }
        );
    }

    /// Rows from an orchd without background work still parse (and the other way round:
    /// the new fields are plain additions an old client ignores).
    #[test]
    fn rows_without_background_still_parse() {
        let pane: PaneInfo = serde_json::from_value(json!({"id":"p1","name":null,"argv":[],
            "cwd":"/","pid":null,"state":"running","exit_code":null,"rows":1,"cols":1,
            "clients":0,"title":"","created_unix":0}))
        .unwrap();
        assert!(pane.background.is_empty() && !pane.background_overflow);
        let agent: AgentRow = serde_json::from_value(json!({"name":"a","kind":"claude",
            "pane":null,"cwd":null,"status":"idle","status_text":null,"last_seen_ms":0}))
        .unwrap();
        assert!(agent.background.is_empty());
        assert!(serde_json::to_value(&agent)
            .unwrap()
            .get("background")
            .is_none());
    }
}
