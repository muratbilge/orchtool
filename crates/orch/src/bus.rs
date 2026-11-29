//! CLI side of the agent bus: timeline, messages, questions, Claude Code hook.

use anyhow::{bail, Result};
use orch_proto::api::{
    AgentRow, BackgroundOp, BackgroundTask, MessageRow, PaneBackground, QuestionRow, Request,
    SendMessage, Stream,
};
use orch_proto::client::{register_request, Conn};
use std::io::Read;
use std::path::Path;
use std::time::Duration;

/// Local "HH:MM:SS" for a unix-ms timestamp.
pub(crate) fn clock(ts_ms: i64) -> String {
    let t = (ts_ms / 1000) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&t, &mut tm);
    }
    format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
}

fn color() -> bool {
    std::io::IsTerminal::is_terminal(&std::io::stdout()) && std::env::var_os("NO_COLOR").is_none()
}

fn row_line(m: &MessageRow) -> String {
    let c = color();
    let (dim, bold, reset) = if c {
        ("\x1b[2m", "\x1b[1m", "\x1b[m")
    } else {
        ("", "", "")
    };
    let tag = match (m.kind.as_str(), m.question) {
        ("ask", Some(q)) => format!(" {bold}❓#{q}{reset}"),
        ("answer", Some(q)) => format!(" {bold}✅#{q}{reset}"),
        ("msg", _) => String::new(),
        (k, _) => format!(" [{k}]"),
    };
    let thread = m
        .thread
        .as_deref()
        .map(|t| format!(" {dim}#{t}{reset}"))
        .unwrap_or_default();
    format!(
        "{dim}{}{reset} {bold}{}{reset} → {}{tag}{thread}: {}",
        clock(m.ts_ms),
        m.from,
        m.to,
        m.text.replace('\n', "\n    ")
    )
}

pub async fn agents(conn: &mut Conn, json: bool) -> Result<()> {
    let v = conn.request(&Request::ListAgents {}).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    let rows: Vec<AgentRow> = serde_json::from_value(v["agents"].clone())?;
    println!("NAME                       KIND     STATUS    SEEN      PANE              NOTE");
    for a in rows {
        // "idle +2": idle at its prompt, with 2 background tasks still running.
        let more = if a.background_overflow { "…" } else { "" };
        let status = match a.background.len() {
            0 if more.is_empty() => a.status.clone(),
            n => format!("{} +{n}{more}", a.status),
        };
        println!(
            "{:<26} {:<8} {:<9} {:<9} {:<17} {}",
            a.name,
            a.kind,
            status,
            clock(a.last_seen_ms),
            a.pane.unwrap_or_default(),
            a.status_text.unwrap_or_default()
        );
        if !a.background.is_empty() || a.background_overflow {
            println!(
                "    {}",
                background_line(&a.background, a.background_overflow)
            );
        }
    }
    Ok(())
}

/// "background: subagent Explore (3m), shell `npm test` (12s)" for `orch ls` / `orch agents`.
pub(crate) fn background_line(tasks: &[BackgroundTask], overflow: bool) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    let items: Vec<String> = tasks
        .iter()
        .map(|t| {
            let label = match (t.kind.as_str(), t.label.is_empty()) {
                (_, true) => String::new(),
                ("shell", false) => format!(" `{}`", t.label),
                _ => format!(" {}", t.label),
            };
            format!(
                "{}{label} ({})",
                t.kind,
                age((now - t.since_ms).max(0) / 1000)
            )
        })
        .collect();
    let more = if overflow {
        " and more than orchd lists"
    } else {
        ""
    };
    format!("background: {}{more}", items.join(", "))
}

fn age(secs: i64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 7200 => format!("{}m", s / 60),
        s => format!("{}h", s / 3600),
    }
}

pub async fn tail(mut conn: Conn, follow: bool, lines: usize) -> Result<()> {
    if !follow {
        let v = conn
            .request(&Request::Log {
                after: None,
                limit: Some(lines),
                follow: false,
            })
            .await?;
        let rows: Vec<MessageRow> = serde_json::from_value(v["messages"].clone())?;
        for r in rows {
            println!("{}", row_line(&r));
        }
        return Ok(());
    }
    let (mut reader, mut writer) = conn.into_parts();
    let req = Request::Log {
        after: None,
        limit: Some(lines),
        follow: true,
    };
    writer
        .send_body("tail", serde_json::to_value(&req)?)
        .await?;
    while let Some(f) = reader.next().await? {
        if let Ok(Stream::Timeline { row }) = serde_json::from_value::<Stream>(f.body) {
            println!("{}", row_line(&row));
        }
    }
    Ok(())
}

pub async fn msg(conn: &mut Conn, from: &str, to: &str, text: &str, wake: bool) -> Result<()> {
    let v = conn
        .request(&Request::SendMessage(SendMessage {
            from: from.into(),
            to: to.into(),
            text: text.into(),
            thread: None,
            wake,
        }))
        .await?;
    println!("sent #{}", v["id"]);
    if let Some(label) = v["woke"].as_str() {
        println!("woke {label}");
    }
    if let Some(e) = v["wake_error"].as_str() {
        eprintln!("orch: the message is kept, but waking the workspace failed: {e}");
    }
    Ok(())
}

pub async fn inbox(conn: &mut Conn, name: &str, wait: u64, peek: bool) -> Result<()> {
    let v = conn
        .request(&Request::Inbox {
            delivered: Vec::new(),
            name: name.into(),
            wait_ms: Some(wait * 1000),
        })
        .await?;
    let rows: Vec<MessageRow> = serde_json::from_value(v["messages"].clone())?;
    if rows.is_empty() {
        println!("no new messages");
    }
    for r in &rows {
        println!("{}", row_line(r));
    }
    if !peek && !rows.is_empty() {
        conn.request(&Request::Ack {
            name: name.into(),
            ids: rows.iter().map(|r| r.id).collect(),
        })
        .await?;
    }
    Ok(())
}

fn print_question(q: &QuestionRow) {
    println!(
        "#{} {} [{}] {}: {}",
        q.id,
        clock(q.ts_ms),
        q.state,
        q.from,
        q.text
    );
    for (i, o) in q.options.iter().enumerate() {
        println!("    {}) {o}", i + 1);
    }
    if let Some(a) = &q.answer {
        println!("    → {a} (by {})", q.answered_by.as_deref().unwrap_or("?"));
    }
}

pub async fn questions(conn: &mut Conn, all: bool) -> Result<()> {
    let v = conn.request(&Request::ListQuestions { all }).await?;
    let rows: Vec<QuestionRow> = serde_json::from_value(v["questions"].clone())?;
    if rows.is_empty() {
        println!("no open questions");
    }
    for q in rows {
        print_question(&q);
    }
    Ok(())
}

pub async fn answer(conn: &mut Conn, id: i64, text: &str, by: &str, literal: bool) -> Result<()> {
    // A bare number picks that option (unless --literal).
    let mut text = text.to_string();
    if let (false, Ok(n)) = (literal, text.trim().parse::<usize>()) {
        let v = conn.request(&Request::ListQuestions { all: true }).await?;
        let rows: Vec<QuestionRow> = serde_json::from_value(v["questions"].clone())?;
        if let Some(opt) = rows
            .iter()
            .find(|q| q.id == id)
            .and_then(|q| q.options.get(n.wrapping_sub(1)))
        {
            text = opt.clone();
        }
    }
    let v = conn
        .request(&Request::Answer {
            id,
            answer: text,
            by: by.into(),
        })
        .await?;
    let q: QuestionRow = serde_json::from_value(v["question"].clone())?;
    if v["won"].as_bool() == Some(true) {
        println!("answered #{id} → {}", q.from);
    } else {
        // Exit 11: first answer wins; the existing answer goes with the message.
        return Err(crate::exit::CliError::Answered(format!(
            "#{id} was already answered by {}: {}",
            q.answered_by.unwrap_or_default(),
            q.answer.unwrap_or_default()
        ))
        .into());
    }
    Ok(())
}

pub async fn ask(
    conn: &mut Conn,
    from: Option<String>,
    text: &str,
    options: Vec<String>,
    wait: u64,
) -> Result<()> {
    let from = match from {
        Some(f) => f,
        None => {
            let v = conn
                .request(&Request::RegisterAgent(register_request("shell")))
                .await?;
            v["name"].as_str().unwrap_or("shell").to_string()
        }
    };
    let q = conn
        .request(&Request::Ask {
            from,
            text: text.into(),
            options,
        })
        .await?;
    let id = q["id"].as_i64().unwrap_or(0);
    if wait == 0 {
        println!("#{id}");
        return Ok(());
    }
    let v = conn
        .request(&Request::AskWait {
            id,
            wait_ms: Some(wait * 1000),
        })
        .await?;
    let q: QuestionRow = serde_json::from_value(v)?;
    match q.answer {
        Some(a) => println!("{a}"),
        None => bail!("question #{id} not answered within {wait} s"),
    }
    Ok(())
}

/// The local orch pane (`orch:pN`) of `ORCH_PANE`, else None (herdr, none, malformed).
fn local_pane(pane: Option<&str>) -> Option<&str> {
    let p = pane?.strip_prefix("orch:")?;
    p.strip_prefix('p')
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .then_some(p)
}

/// Statuses in a `background_tasks` entry that mean it is over. Claude 2.1.332 was only seen
/// sending "running"; anything not known to be finished counts as running (a wrong "running"
/// only refuses a sleep until the next snapshot, a wrong "finished" lets a sleep end it).
const FINISHED: &[&str] = &[
    "completed",
    "complete",
    "done",
    "finished",
    "failed",
    "error",
    "killed",
    "stopped",
    "cancelled",
    "canceled",
    "exited",
];

/// One `background_tasks` entry as a task (None without an id or when it is over).
fn snapshot_task(t: &serde_json::Value) -> Option<BackgroundTask> {
    let id = t["id"].as_str()?;
    if t["status"]
        .as_str()
        .is_some_and(|s| FINISHED.contains(&s.to_ascii_lowercase().as_str()))
    {
        return None;
    }
    let kind = t["type"].as_str().unwrap_or("other");
    let field = |k: &str| t[k].as_str().filter(|s| !s.trim().is_empty());
    let label = match kind {
        "subagent" => field("agent_type")
            .or(field("name"))
            .or(field("description")),
        "shell" => field("command").or(field("description")),
        _ => field("description")
            .or(field("name"))
            .or(field("agent_type")),
    };
    Some(BackgroundTask {
        id: id.into(),
        kind: kind.into(),
        label: label.unwrap_or_default().into(),
        since_ms: 0,
    })
}

/// The `set` for a `background_tasks` snapshot (None when the event has none); `ended`: the
/// subagent this event says ended (SubagentStop's snapshot still lists it as running).
fn snapshot_op(ev: &serde_json::Value, ended: Option<&str>) -> Option<BackgroundOp> {
    let tasks = ev["background_tasks"].as_array()?;
    Some(BackgroundOp::Set {
        tasks: tasks.iter().filter_map(snapshot_task).collect(),
        ended: ended.map(String::from),
    })
}

fn subagent(ev: &serde_json::Value) -> Option<BackgroundTask> {
    Some(BackgroundTask {
        id: ev["agent_id"].as_str()?.into(),
        kind: "subagent".into(),
        label: ev["agent_type"].as_str().unwrap_or_default().into(),
        since_ms: 0,
    })
}

/// What a hook event says about the pane's background work (`pane.background`): at most one
/// report, which orchd applies in one step to the payload's session.
/// Claude (verified with 2.1.332, fixtures in tests/fixtures/claude-hooks): SubagentStart /
/// SubagentStop come for background subagents too, also after the main Stop; Stop and
/// SubagentStop carry `background_tasks`, the session's snapshot (SubagentStop's still lists
/// the stopping one: the report names it as ended, and orchd never brings an ended id back).
/// Codex 0.171.0 (from its docs and source, payloads not seen): SubagentStart when a child
/// starts, SubagentStop at each of its turn stops; no snapshot. A compacted root keeps its
/// children.
fn background_op(kind: &str, ev: &serde_json::Value) -> Option<BackgroundOp> {
    let event = ev["hook_event_name"].as_str()?;
    let fresh = |sources: &[Option<&str>]| {
        sources
            .contains(&ev["source"].as_str())
            .then_some(BackgroundOp::Clear {})
    };
    match (kind, event) {
        (_, "SubagentStart") => Some(BackgroundOp::Start {
            task: subagent(ev)?,
        }),
        ("codex", "SubagentStop") => Some(BackgroundOp::End {
            id: ev["agent_id"].as_str()?.into(),
        }),
        (_, "SubagentStop") => {
            let id = ev["agent_id"].as_str();
            snapshot_op(ev, id).or_else(|| Some(BackgroundOp::End { id: id?.into() }))
        }
        ("codex", "SessionStart") => fresh(&[None, Some("startup"), Some("resume")]),
        ("codex", _) => None,
        (_, "Stop") => snapshot_op(ev, None),
        (_, "SessionStart") => fresh(&[Some("startup"), Some("resume")]),
        (_, "SessionEnd") => Some(BackgroundOp::Clear {}),
        _ => None,
    }
}

/// A tool or prompt event from inside a subagent (it carries `agent_id`) says nothing about
/// the main agent's turn: it must not make the session "working".
fn sets_working(ev: &serde_json::Value) -> bool {
    matches!(
        ev["hook_event_name"].as_str(),
        Some("UserPromptSubmit" | "PreToolUse" | "PostToolUse")
    ) && ev["agent_id"].as_str().is_none()
}

/// Sends the event's background report for this pane, made at `at_ms` (when the hook started).
/// Quiet: a refusal (not from the pane's process tree) or an old orchd changes nothing.
async fn report_background(
    conn: &mut Conn,
    kind: &str,
    pane: Option<&str>,
    ev: &serde_json::Value,
    at_ms: i64,
) {
    let (Some(pane), Some(op)) = (local_pane(pane), background_op(kind, ev)) else {
        return;
    };
    let _ = conn
        .request(&Request::PaneBackground(PaneBackground {
            pane: pane.into(),
            reporter_pid: std::process::id(),
            agent: kind.into(),
            session: ev["session_id"].as_str().unwrap_or_default().into(),
            at_ms: Some(at_ms),
            op,
        }))
        .await;
}

/// Codex lifecycle hooks identify the session explicitly, never by cwd or rollout mtime.
/// Require a local pane and SessionStart; turn IDs and notification IDs are not thread IDs.
fn codex_session<'a>(ev: &'a serde_json::Value, pane: Option<&str>) -> Option<&'a str> {
    local_pane(pane)?;
    if ev["hook_event_name"] != "SessionStart" {
        return None;
    }
    let id = ev["session_id"].as_str()?;
    (id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        }))
    .then_some(id)
}

/// Claude Code hook: keep the agent's status current and hand it unread bus messages when
/// it stops. Must never break Claude: any problem → exit quietly, print nothing.
/// Wired as `orch hook` for SessionStart, UserPromptSubmit, PreToolUse, Notification, Stop,
/// and for the pane's background work SubagentStart, SubagentStop, SessionEnd.
/// `--kind codex`: SessionStart (identity), SubagentStart / SubagentStop (background work).
pub async fn hook(socket: &Path, kind: &str) {
    // First of all: the time this hook's information is from (newer reports win in orchd).
    let at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    let mut input = String::new();
    let _ = std::io::stdin().take(1 << 20).read_to_string(&mut input);
    let ev: serde_json::Value = serde_json::from_str(&input).unwrap_or_default();
    let event = ev["hook_event_name"].as_str().unwrap_or("").to_string();
    let mut reg = register_request(kind);
    if kind == "codex" {
        let subagent_event = matches!(event.as_str(), "SubagentStart" | "SubagentStop");
        if subagent_event && local_pane(reg.pane.as_deref()).is_some() {
            // A Codex sub-agent: its pane's background work only, no identity.
            let pane = reg.pane.clone();
            let run = async {
                let mut conn = Conn::unix(socket).await.ok()?;
                report_background(&mut conn, kind, pane.as_deref(), &ev, at_ms).await;
                Some(())
            };
            let _ = tokio::time::timeout(Duration::from_secs(3), run).await;
            return;
        }
        let Some(id) = codex_session(&ev, reg.pane.as_deref()) else {
            eprintln!(
                "orch hook: ignored Codex event without a SessionStart UUID and local ORCH_PANE"
            );
            return;
        };
        reg.instance = Some(format!("codex-session:{id}"));
    } else {
        reg.instance = ev["session_id"]
            .as_str()
            .map(|s| format!("{kind}-session:{s}"));
    }
    let run = async {
        // Do not start orchd from a hook: if it is not running there is nothing to report.
        let mut conn = Conn::unix(socket).await.ok()?;
        // Identity only, with process ancestry proof. A shared server's environment is
        // NOT a per-client identity; reject rather than writing another pane's session.
        if kind == "codex" {
            let id = codex_session(&ev, reg.pane.as_deref())?;
            if let Err(e) = conn
                .request(&Request::ReportSession {
                    pane: reg.pane.clone()?,
                    session_id: id.into(),
                    reporter_pid: std::process::id(),
                })
                .await
            {
                eprintln!("orch hook: Codex session not recorded: {e}");
            }
            // A new or resumed session has no sub-agents of the last one running.
            report_background(&mut conn, kind, reg.pane.as_deref(), &ev, at_ms).await;
            return Some(());
        }
        report_background(&mut conn, kind, reg.pane.as_deref(), &ev, at_ms).await;
        let me = conn.request(&Request::RegisterAgent(reg)).await.ok()?;
        let me = me["name"].as_str()?.to_string();
        let status = |s: &str, t: Option<String>| Request::SetStatus {
            name: me.clone(),
            status: s.into(),
            text: t,
        };
        match event.as_str() {
            "UserPromptSubmit" | "PreToolUse" | "PostToolUse" if sets_working(&ev) => {
                conn.request(&status("working", None)).await.ok()?;
            }
            "SessionStart" => {
                conn.request(&status("idle", Some("session started".into())))
                    .await
                    .ok()?;
            }
            "Notification" => {
                let text = ev["message"].as_str().unwrap_or("").to_string();
                let s = if text.to_lowercase().contains("permission") {
                    "blocked"
                } else {
                    "idle"
                };
                conn.request(&status(s, Some(text))).await.ok()?;
            }
            "Stop" => {
                let v = conn
                    .request(&Request::Inbox {
                        delivered: Vec::new(),
                        name: me.clone(),
                        wait_ms: Some(0),
                    })
                    .await
                    .ok()?;
                let rows: Vec<MessageRow> = serde_json::from_value(v["messages"].clone()).ok()?;
                if rows.is_empty() {
                    conn.request(&status("idle", None)).await.ok()?;
                    return Some(());
                }
                let mut reason = String::from("New messages for you on the orch bus:");
                for m in &rows {
                    reason.push_str(&format!("\n- from {} ({}): {}", m.from, m.kind, m.text));
                }
                reason.push_str("\nHandle them (reply with the orch send_message tool if needed).");
                // Hand over first, consume after: if anything below fails, the messages
                // stay unread and come again at the next Stop (at-least-once).
                {
                    use std::io::Write as _;
                    let mut out = std::io::stdout();
                    let line = serde_json::json!({ "decision": "block", "reason": reason });
                    writeln!(out, "{line}").ok()?;
                    out.flush().ok()?;
                }
                conn.request(&Request::Ack {
                    name: me.clone(),
                    ids: rows.iter().map(|r| r.id).collect(),
                })
                .await
                .ok()?;
                let _ = conn
                    .request(&status("working", Some("handling bus messages".into())))
                    .await;
            }
            _ => {}
        }
        Some(())
    };
    let _ = tokio::time::timeout(Duration::from_secs(3), run).await;
}

#[cfg(test)]
mod session_tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn codex_session_is_explicit_and_bound_to_a_local_pane() {
        let ids = [
            "11111111-1111-4111-8111-111111111111",
            "22222222-2222-4222-8222-222222222222",
        ];
        for (i, id) in ids.iter().enumerate() {
            let ev = json!({"hook_event_name":"SessionStart","session_id":id,"cwd":"/same","source":"resume"});
            assert_eq!(
                codex_session(&ev, Some(&format!("orch:p{}", i + 1))),
                Some(*id)
            );
            assert!(codex_session(&ev, None).is_none());
            assert!(codex_session(&ev, Some("herdr:p1")).is_none());
        }
        for ev in [
            json!({"hook_event_name":"Stop","session_id":ids[0]}),
            json!({"hook_event_name":"SessionStart","turn_id":ids[0]}),
            json!({"hook_event_name":"SessionStart","session_id":"bad"}),
            json!({"type":"agent-turn-complete","thread-id":ids[0]}),
        ] {
            assert!(codex_session(&ev, Some("orch:p1")).is_none());
        }
    }
}

#[cfg(test)]
mod background_tests {
    use super::*;
    use serde_json::json;

    /// Real Claude Code 2.1.332 hook payloads (trimmed), captured from `claude -p` runs that
    /// started a background subagent and a background `sleep 20`.
    fn fixture(name: &str) -> serde_json::Value {
        let path = format!(
            "{}/tests/fixtures/claude-hooks/{name}.json",
            env!("CARGO_MANIFEST_DIR")
        );
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn ids(op: &BackgroundOp) -> Vec<(String, String, String)> {
        match op {
            BackgroundOp::Set { tasks, .. } => tasks
                .iter()
                .map(|t| (t.id.clone(), t.kind.clone(), t.label.clone()))
                .collect(),
            other => panic!("not a set: {other:?}"),
        }
    }

    fn t(id: &str, kind: &str, label: &str) -> (String, String, String) {
        (id.into(), kind.into(), label.into())
    }

    fn op(kind: &str, ev: &serde_json::Value) -> BackgroundOp {
        background_op(kind, ev).unwrap()
    }

    fn end(id: &str) -> BackgroundOp {
        BackgroundOp::End { id: id.into() }
    }

    fn ended(o: &BackgroundOp) -> Option<&str> {
        match o {
            BackgroundOp::Set { ended, .. } => ended.as_deref(),
            other => panic!("not a set: {other:?}"),
        }
    }

    #[test]
    fn claude_payloads_map_to_background_reports() {
        assert_eq!(
            op("claude", &fixture("subagent-start")),
            BackgroundOp::Start {
                task: BackgroundTask {
                    id: "aa75479a9896b0b01".into(),
                    kind: "subagent".into(),
                    label: "Explore".into(),
                    since_ms: 0,
                }
            }
        );
        // SubagentStop: one report, the snapshot (still listing the stopping one) naming it
        // as ended, so orchd applies both in one step.
        let o = op("claude", &fixture("subagent-stop"));
        assert_eq!(ended(&o), Some("aa75479a9896b0b01"));
        assert_eq!(
            ids(&o),
            [
                t("aa75479a9896b0b01", "subagent", "Explore"),
                t("bcs4mxp8s", "shell", "sleep 20")
            ]
        );
        let o = op("claude", &fixture("subagent-stop-after-stop"));
        assert_eq!(ended(&o), Some("a7ed05a9afff2ea30"));
        // Stop: the snapshot of what still runs behind the prompt.
        let o = op("claude", &fixture("stop-shell-running"));
        assert_eq!(ended(&o), None);
        assert_eq!(ids(&o), [t("bcs4mxp8s", "shell", "sleep 20")]);
        let o = op("claude", &fixture("stop-subagent-running"));
        assert_eq!(
            ids(&o),
            [t("a7ed05a9afff2ea30", "subagent", "general-purpose")]
        );
        assert_eq!(ids(&op("claude", &fixture("stop-nothing-left"))), []);
        assert_eq!(
            op("claude", &fixture("session-start")),
            BackgroundOp::Clear {}
        );
        assert_eq!(
            op("claude", &fixture("session-end")),
            BackgroundOp::Clear {}
        );
        // Tool events (also inside a subagent, or starting a background shell) say nothing.
        assert_eq!(
            background_op("claude", &fixture("pre-tool-use-in-subagent")),
            None
        );
        assert_eq!(
            background_op("claude", &fixture("pre-tool-use-background-shell")),
            None
        );
    }

    /// A tool call inside a subagent must not make the idle main agent "working".
    #[test]
    fn only_the_main_agents_own_events_set_working() {
        assert!(!sets_working(&fixture("pre-tool-use-in-subagent")));
        assert!(sets_working(&fixture("pre-tool-use-background-shell")));
        assert!(sets_working(
            &json!({"hook_event_name":"UserPromptSubmit","session_id":"s"})
        ));
        assert!(!sets_working(
            &json!({"hook_event_name":"PostToolUse","agent_id":"a1"})
        ));
        assert!(!sets_working(&fixture("stop-shell-running")));
    }

    #[test]
    fn claude_payloads_are_read_defensively() {
        // No snapshot: SubagentStop ends that one, Stop says nothing.
        assert_eq!(
            op(
                "claude",
                &json!({"hook_event_name":"SubagentStop","agent_id":"a1"})
            ),
            end("a1")
        );
        assert_eq!(
            background_op("claude", &json!({"hook_event_name":"Stop"})),
            None
        );
        assert_eq!(
            background_op("claude", &json!({"hook_event_name":"SubagentStart"})),
            None
        );
        // Compacting or clearing the conversation does not end background work.
        for source in ["compact", "clear", "fork", "other"] {
            assert_eq!(
                background_op(
                    "claude",
                    &json!({"hook_event_name":"SessionStart","source":source})
                ),
                None
            );
        }
        // Finished entries, entries without an id, unknown kinds and statuses.
        let ev = json!({"hook_event_name":"Stop","background_tasks":[
            {"id":"a","type":"shell","status":"completed","command":"x"},
            {"id":"b","type":"shell","status":"Killed","command":"x"},
            {"type":"shell","status":"running","command":"no id"},
            {"id":"c","type":"monitor","status":"running","description":"watch logs"},
            {"id":"d","type":"workflow","status":"pending","name":"wf"},
            {"id":"e","type":"shell","command":"   ","description":"desc only"},
            {"id":"f","status":"running"},
            "garbage",
        ]});
        assert_eq!(
            ids(&op("claude", &ev)),
            [
                t("c", "monitor", "watch logs"),
                t("d", "workflow", "wf"),
                t("e", "shell", "desc only"),
                t("f", "other", ""),
            ]
        );
    }

    #[test]
    fn codex_subagent_events_map_to_start_and_end() {
        let start = json!({"hook_event_name":"SubagentStart","session_id":"11111111-1111-4111-8111-111111111111",
            "agent_id":"sub-1","agent_type":"explorer","turn_id":"t1"});
        assert_eq!(
            op("codex", &start),
            BackgroundOp::Start {
                task: BackgroundTask {
                    id: "sub-1".into(),
                    kind: "subagent".into(),
                    label: "explorer".into(),
                    since_ms: 0,
                }
            }
        );
        // A snapshot field is not a Codex thing: SubagentStop always ends just that one.
        let stop =
            json!({"hook_event_name":"SubagentStop","agent_id":"sub-1","background_tasks":[]});
        assert_eq!(op("codex", &stop), end("sub-1"));
        // A new or resumed root clears its children; a compacted one keeps them.
        for source in [Some("startup"), Some("resume"), None] {
            let mut ev = json!({"hook_event_name":"SessionStart"});
            if let Some(s) = source {
                ev["source"] = json!(s);
            }
            assert_eq!(op("codex", &ev), BackgroundOp::Clear {});
        }
        for source in ["compact", "clear", "fork"] {
            assert_eq!(
                background_op(
                    "codex",
                    &json!({"hook_event_name":"SessionStart","source":source})
                ),
                None
            );
        }
        for ev in ["Stop", "SessionEnd", "PreToolUse", "Interrupt"] {
            assert_eq!(
                background_op(
                    "codex",
                    &json!({"hook_event_name":ev,"background_tasks":[]})
                ),
                None
            );
        }
    }

    #[test]
    fn only_local_orch_panes_report() {
        assert_eq!(local_pane(Some("orch:p12")), Some("p12"));
        for p in [
            None,
            Some("herdr:w1:p1"),
            Some("orch:x1"),
            Some("orch:p"),
            Some("p1"),
        ] {
            assert_eq!(local_pane(p), None);
        }
    }
}
