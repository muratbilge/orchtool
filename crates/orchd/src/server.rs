//! Socket server: one task per connection; request/reply, or an attach stream.

use crate::bus::{Bus, BusEvent};
use crate::pane::Pane;
use crate::render::Renderer;
use base64::Engine as _;
use orch_proto::api::{AttachMode, AttachPane, NewPane, ReadSource, Request, Role, Stream};
use orch_proto::client::{FrameReader, FrameWriter};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Notify;
use tokio::time::Instant;

/// Minimum time between two frames to one client (~25 fps).
pub const FRAME_INTERVAL: Duration = Duration::from_millis(40);
/// Pause between typed text and the Enter key in `pane.send` (and nudges).
pub const ENTER_DELAY_MS: u64 = 250;
/// Codex paste detection and multi-line pastes need the longer gap. Other single-line
/// input only needs Enter to arrive in a separate burst. Nudges retain their safety delay.
fn send_enter_delay(kind: Option<&str>, text: &str) -> Duration {
    Duration::from_millis(if kind == Some("codex") || text.contains(['\n', '\r']) {
        ENTER_DELAY_MS
    } else {
        20
    })
}
/// How long a conditional send's screen state counts as answered.
const ANSWERED_FOR: Duration = Duration::from_secs(30);
/// Lists for clients leave out an agent unseen for longer than this, unless its pane is live
/// or in a sleeping workspace, or a herdr pane (only the client can tell whether that one is
/// alive: `orch watch` asks herdr). Only the lists: the row stays in the bus.
const AGENT_LIST_MAX_AGE_MS: i64 = 7 * 24 * 3600 * 1000;

/// Lock order (std mutexes; never take an earlier one while holding a later one, and never
/// hold one across an `.await`):
///   `task_gate` (tokio) → limits `state` → `Pane.term` → `Pane.kind` / `answered` /
///   `Pane.master` → leaves.
/// `panes`, `session`, bus `db`, `autosave.state`, `Pane.clients` / `session_hint` /
/// `killer` / `background` are leaves: nothing else is locked under them (copy out with `all_panes()` /
/// `session()`, then call on). Watch-channel reads (`exit_code()`) are fine anywhere.
pub struct Daemon {
    pub task_gate: tokio::sync::Mutex<()>,
    /// Set once shutdown starts: panes dying from `kill_all` are not task failures.
    pub stopping: std::sync::atomic::AtomicBool,
    /// A `daemon.stop` is waiting for transitions to end: no new sleep / wake starts.
    pub(crate) stopping_soon: std::sync::atomic::AtomicBool,
    pub bus: Arc<Bus>,
    pub(crate) session: Mutex<orch_proto::layout::Session>,
    pub(crate) ui_events: tokio::sync::broadcast::Sender<crate::ui::UiEvent>,
    panes: Mutex<BTreeMap<u64, Arc<Pane>>>,
    next_pane: AtomicU64,
    /// Conditional sends that went through: pane → (screen hash, when). First answer wins.
    answered: Mutex<HashMap<String, (String, Instant)>>,
    pub scrollback: usize,
    pub shutdown: Notify,
    /// Where `daemon.stop` with `restart` saves the layout for the next orchd (set by main).
    pub restore_path: std::sync::OnceLock<std::path::PathBuf>,
    /// The layout kept on disk for an unplanned stop (`autosave.json`, set by main).
    pub autosave: crate::autosave::Autosave,
    /// The durable record of sleeping workspaces (`sleepstore.rs`).
    pub sleep_store: crate::sleepstore::Store,
    /// Workspaces going to sleep or waking right now (by id): no layout change, input, task or
    /// nudge reaches them, and no second transition starts. A leaf lock.
    pub(crate) transitions: Mutex<HashMap<String, crate::sleep::Transit>>,
    /// Requests that are writing into a pane right now (pane → count): a sleep waits for them
    /// to finish (taken after `transitions`).
    pub(crate) inflight: Mutex<HashMap<String, usize>>,
    /// Sleepers read at start-up until they are installed (their panes count as asleep).
    pub(crate) loading_sleepers: Mutex<Vec<orch_proto::layout::Sleeping>>,
    /// Programs of a workspace that could not be ended (sleep, or a failed wake), by workspace
    /// id: it can't wake while one runs. In memory: a restart ends them anyway.
    pub(crate) strays: Mutex<HashMap<String, Vec<String>>>,
}

/// Who sent a report from a pane's tree (`codex_ancestor`).
#[derive(Debug, PartialEq, Eq)]
enum Reporter {
    /// Under a Codex process: `dedicated` when that Codex runs with `--no-daemon`.
    Codex { dedicated: bool },
    /// Under no Codex.
    Other,
}

/// None: `pid` is not the pane's program or under it.
fn reporter(p: &Pane, pid: u32) -> Option<Reporter> {
    let codex =
        crate::conversation::codex_ancestor(std::path::Path::new("/proc"), p.pid?, &p.argv, pid)?;
    Some(match codex {
        Some(argv) => Reporter::Codex {
            dedicated: argv.iter().any(|a| a == "--no-daemon"),
        },
        None => Reporter::Other,
    })
}

/// Reports that must come from a pane's process tree name the connecting process (the socket
/// peer), never a pid the message claims. Unknown peer → 0, which is in no tree. A connection
/// through `orch proxy` (`--host`) has the proxy as its peer, outside every pane: refused.
fn bind_reporter(req: Request, peer: u32) -> Request {
    match req {
        Request::ReportSession {
            pane, session_id, ..
        } => Request::ReportSession {
            pane,
            session_id,
            reporter_pid: peer,
        },
        Request::PaneBackground(mut b) => {
            b.reporter_pid = peer;
            Request::PaneBackground(b)
        }
        other => other,
    }
}

#[derive(Debug)]
pub struct ApiError {
    pub code: &'static str,
    pub message: String,
}

fn bus_err(e: anyhow::Error) -> ApiError {
    err("bus", format!("{e:#}"))
}

pub(crate) fn err(code: &'static str, message: impl Into<String>) -> ApiError {
    ApiError {
        code,
        message: message.into(),
    }
}

impl Daemon {
    pub fn new(scrollback: usize, bus: Arc<Bus>) -> Arc<Self> {
        Arc::new(Self {
            task_gate: tokio::sync::Mutex::new(()),
            stopping: std::sync::atomic::AtomicBool::new(false),
            stopping_soon: std::sync::atomic::AtomicBool::new(false),
            bus,
            session: Mutex::new(orch_proto::layout::Session::default()),
            ui_events: tokio::sync::broadcast::channel(256).0,
            panes: Mutex::new(BTreeMap::new()),
            next_pane: AtomicU64::new(1),
            answered: Mutex::new(HashMap::new()),
            scrollback,
            shutdown: Notify::new(),
            restore_path: Default::default(),
            autosave: Default::default(),
            sleep_store: Default::default(),
            transitions: Default::default(),
            inflight: Default::default(),
            loading_sleepers: Default::default(),
            strays: Default::default(),
        })
    }

    pub(crate) fn all_panes(&self) -> Vec<Arc<Pane>> {
        self.panes.lock().unwrap().values().cloned().collect()
    }

    pub(crate) fn find(&self, key: &str) -> Result<Arc<Pane>, ApiError> {
        let panes = self.panes.lock().unwrap();
        panes
            .values()
            .find(|p| p.id == key)
            .or_else(|| panes.values().find(|p| p.name.as_deref() == Some(key)))
            .cloned()
            .ok_or_else(|| err("no_pane", format!("no pane {key:?}")))
    }

    pub(crate) fn new_pane(&self, req: NewPane) -> Result<Arc<Pane>, ApiError> {
        self.new_pane_in(req, None, None)
    }

    /// `new_pane` that, with `reserve_for`, joins that workspace's reservation (a wake) before
    /// the pane can be found by anything else, and with `note` starts with that note on its
    /// screen (`Pane::spawn`; a refused agent start).
    pub(crate) fn new_pane_in(
        &self,
        req: NewPane,
        reserve_for: Option<&str>,
        note: Option<&str>,
    ) -> Result<Arc<Pane>, ApiError> {
        if let Some(name) = &req.name {
            if name.is_empty() || name.starts_with('p') && name[1..].parse::<u64>().is_ok() {
                return Err(err(
                    "bad_name",
                    "names must not look like pane ids (p<number>)",
                ));
            }
            let taken = self
                .panes
                .lock()
                .unwrap()
                .values()
                .any(|p| p.name.as_deref() == Some(name.as_str()) && p.exit_code().is_none());
            if taken {
                return Err(err(
                    "name_taken",
                    format!("a running pane is named {name:?}"),
                ));
            }
        }
        // Pane ids never repeat, not even across orchd restarts: agent identities and
        // nudges are keyed by pane, so a reused id would hand an old identity to a new program.
        let n = self
            .bus
            .next_counter("next_pane")
            .unwrap_or_else(|_| self.next_pane.fetch_add(1, Ordering::SeqCst) + 1_000_000);
        if let Some(ws) = reserve_for {
            self.reserve_panes(ws, &[format!("p{n}")]);
        }
        let pane = Pane::spawn(format!("p{n}"), req, self.scrollback, note)
            .map_err(|e| err("spawn_failed", format!("{e:#}")))?;
        self.panes.lock().unwrap().insert(n, Arc::clone(&pane));
        Ok(pane)
    }

    /// SIGHUP (like closing a terminal), then SIGTERM, then SIGKILL to the process group.
    /// The pane is only forgotten once its program is really gone.
    pub(crate) async fn kill(&self, key: &str) -> Result<(), ApiError> {
        let pane = self.find(key)?;
        if crate::fault::value("kill_fail").is_some_and(|name| pane.name.as_deref() == Some(name)) {
            return Err(err(
                "kill_failed",
                format!("{} survived (injected)", pane.id),
            ));
        }
        let mut exit = pane.subscribe_exit();
        for step in 0..3 {
            if pane.exit_code().is_some() {
                break;
            }
            match step {
                0 => pane.kill(),
                1 => pane.signal_group(libc::SIGTERM),
                _ => pane.signal_group(libc::SIGKILL),
            }
            let wait = exit.wait_for(|e| e.is_some());
            let _ = tokio::time::timeout(Duration::from_millis(1500), wait).await;
        }
        if pane.exit_code().is_none() {
            return Err(err(
                "kill_failed",
                format!("{} is still running after SIGKILL", pane.id),
            ));
        }
        self.panes
            .lock()
            .unwrap()
            .retain(|_, p| !Arc::ptr_eq(p, &pane));
        self.expire_questions().map_err(bus_err)?;
        Ok(())
    }

    pub fn kill_all(&self) {
        self.stopping
            .store(true, std::sync::atomic::Ordering::SeqCst);
        for pane in self.all_panes() {
            pane.kill();
            pane.signal_group(libc::SIGTERM);
        }
    }

    /// Wakes `ws` for a request that asked for it; the outcome goes into the reply
    /// (`woke`: its label, or `wake_error`), the request itself already succeeded.
    async fn wake_into(self: &Arc<Self>, v: &mut Value, ws: &str) {
        let d = Arc::clone(self);
        let key = ws.to_string();
        match tokio::spawn(async move { d.wake_workspace(&key).await }).await {
            Ok(Ok(r)) => {
                let id = r["workspace"].as_str().unwrap_or_default().to_string();
                v["woke"] = json!(self.session().workspace(&id).map(|w| w.label.clone()));
            }
            Ok(Err(e)) => v["wake_error"] = json!(e.message),
            Err(e) => v["wake_error"] = json!(e.to_string()),
        }
    }

    /// The bus agents for clients, each with its orch pane's background work. An agent unseen
    /// for longer than `AGENT_LIST_MAX_AGE_MS` is left out unless its pane is live or asleep.
    /// Its row stays in the bus, so it is listed again once it is seen.
    pub(crate) fn agent_rows(&self) -> anyhow::Result<Vec<orch_proto::api::AgentRow>> {
        self.agent_rows_at(crate::bus::now_ms())
    }

    fn agent_rows_at(&self, now_ms: i64) -> anyhow::Result<Vec<orch_proto::api::AgentRow>> {
        let mut rows = self.bus.agents()?;
        let (live, asleep) = self.live_and_asleep();
        rows.retain(|a| {
            now_ms - a.last_seen_ms <= AGENT_LIST_MAX_AGE_MS
                || a.pane.as_ref().is_some_and(|p| {
                    live.contains(p) || asleep.contains(p) || p.starts_with("herdr:")
                })
        });
        let panes = self.all_panes();
        for a in &mut rows {
            let Some(id) = a.pane.as_deref().and_then(|p| p.strip_prefix("orch:")) else {
                continue;
            };
            if let Some(p) = panes.iter().find(|p| p.id == id) {
                (a.background, a.background_overflow) = p.background_state();
            }
        }
        Ok(rows)
    }

    /// The panes (as `orch:pN`) whose program runs, and those in a sleeping workspace.
    /// Live is read first: a sleep records its sleeper before it ends a pane, so a pane no
    /// longer live is then found asleep.
    fn live_and_asleep(&self) -> (HashSet<String>, HashSet<String>) {
        let live = self
            .all_panes()
            .iter()
            .filter(|p| p.exit_code().is_none())
            .map(|p| format!("orch:{}", p.id))
            .collect();
        let asleep = self
            .asleep_panes()
            .into_iter()
            .map(|p| format!("orch:{p}"))
            .collect();
        (live, asleep)
    }

    pub fn expire_questions(&self) -> anyhow::Result<usize> {
        // An agent in a sleeping workspace keeps its questions: answered, they wait for it.
        let (live, asleep) = self.live_and_asleep();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        self.bus.expire_questions(&live, &asleep, now)
    }

    async fn handle(self: &Arc<Self>, req: Request) -> Result<Value, ApiError> {
        match req {
            Request::ReportSession {
                pane,
                session_id,
                reporter_pid,
            } => {
                let p = self.find(pane.strip_prefix("orch:").unwrap_or(&pane))?;
                if !matches!(
                    reporter(&p, reporter_pid),
                    Some(Reporter::Codex { dedicated: true })
                ) || p.exit_code().is_some()
                    || !crate::conversation::uuid(&session_id)
                {
                    return Err(err("session_origin", "Codex session report is not from this pane's process tree; use codex --no-daemon"));
                }
                p.set_kind("codex");
                p.remember_session("codex", &session_id);
                Ok(json!({"recorded":true}))
            }
            Request::PaneBackground(b) => {
                let p = self.find(b.pane.strip_prefix("orch:").unwrap_or(&b.pane))?;
                // The reporter's own ancestors decide: under a Codex it is Codex's report and
                // that Codex must be a dedicated client (a shared app-server's ORCH_PANE may be
                // another pane's); otherwise it must not claim to be Codex.
                let ok = match reporter(&p, b.reporter_pid) {
                    Some(Reporter::Codex { dedicated }) => dedicated,
                    Some(Reporter::Other) => b.agent != "codex",
                    None => false,
                };
                if !ok || p.exit_code().is_some() {
                    return Err(err(
                        "background_origin",
                        "background report is not from this pane's process tree (Codex: use codex --no-daemon)",
                    ));
                }
                if p.background_apply(&b.session, b.op, b.at_ms) {
                    let _ = self.ui_events.send(crate::ui::UiEvent::Panes);
                    let _ = self.ui_events.send(crate::ui::UiEvent::Agents);
                }
                Ok(json!({ "pane": p.id, "tasks": p.background().len() }))
            }
            Request::TaskAdd {
                target,
                text,
                created_by,
                after,
                wake,
            } => {
                self.task_target(&target)?;
                let text = text.replace("\r\n", "\n").replace('\r', "\n");
                if text.trim().is_empty()
                    || text
                        .chars()
                        .any(|c| c.is_control() && c != '\n' && c != '\t')
                {
                    return Err(err("bad_task", "task text must be nonempty plain text"));
                }
                if let Some(id) = after {
                    if self.bus.task(id).map_err(bus_err)?.is_none() {
                        return Err(err("no_task", "unknown dependency"));
                    }
                }
                let mut v = serde_json::to_value(
                    self.bus
                        .task_add(&target, &text, &created_by, after)
                        .map_err(bus_err)?,
                )
                .unwrap();
                // Only on request: the task's workspace sleeps → wake it (the task is queued
                // either way and dispatches as usual once an agent is back).
                // The workspace the task validation resolved (task targets are labels): the
                // sleeper with that label, by its id, never another one by id-first lookup.
                let (label, _) = crate::tasks::parts(&target);
                let asleep = self
                    .session()
                    .sleeping
                    .iter()
                    .find(|s| s.workspace.label == label)
                    .map(|s| s.workspace.id.clone());
                if let (true, Some(id)) = (wake, asleep) {
                    self.wake_into(&mut v, &id).await;
                }
                Ok(v)
            }
            Request::TaskList { all } => {
                Ok(json!({"tasks": self.bus.tasks(all).map_err(bus_err)?}))
            }
            Request::TaskCancel { id } => {
                let _gate = self.task_gate.lock().await;
                if self.bus.task(id).map_err(bus_err)?.is_none() {
                    return Err(err("no_task", "unknown task"));
                }
                let t = self
                    .bus
                    .task_finish(id, "cancelled", None)
                    .map_err(bus_err)?
                    .ok_or_else(|| err("task_state", "task is terminal"))?;
                Ok(serde_json::to_value(t).unwrap())
            }
            Request::TaskDone { id, pane } => {
                let _gate = self.task_gate.lock().await;
                let id = match id {
                    Some(id) => id,
                    None => {
                        let p = pane.as_deref().ok_or_else(|| {
                            err("no_task", "specify an id or run inside the task pane")
                        })?;
                        let p = p.strip_prefix("orch:").unwrap_or(p);
                        self.bus
                            .tasks(false)
                            .map_err(bus_err)?
                            .iter()
                            .find(|t| t.state == "running" && t.pane.as_deref() == Some(p))
                            .map(|t| t.id)
                            .ok_or_else(|| err("no_task", "no running task for this pane"))?
                    }
                };
                if self.bus.task(id).map_err(bus_err)?.is_none() {
                    return Err(err("no_task", "unknown task"));
                }
                let t = self
                    .bus
                    .task_finish(id, "done", None)
                    .map_err(bus_err)?
                    .ok_or_else(|| err("task_state", "task is not running"))?;
                Ok(serde_json::to_value(t).unwrap())
            }
            Request::Ping {} => Ok(json!({"pong": true, "version": orch_proto::VERSION,
                "pid": std::process::id()})),
            Request::NewPane(req) => {
                let info = self.new_pane(req)?.info();
                self.place_new_pane(&info)?;
                let _ = self.ui_events.send(crate::ui::UiEvent::Panes);
                Ok(serde_json::to_value(info).unwrap())
            }
            Request::UiGet {} => Ok(serde_json::to_value(self.session()).unwrap()),
            Request::Ui(op) => self.ui_op(op).await,
            Request::ListPanes {} => {
                // `info()` takes the limits lock: never call it under `panes` (lock order).
                Ok(json!({ "panes": self.pane_infos() }))
            }
            Request::Read(r) => {
                let pane = self.find(&r.pane)?;
                let mut term = pane.term.lock().unwrap();
                let text = match r.source {
                    ReadSource::Visible => term.visible_text(),
                    ReadSource::Recent => term.recent_text(r.lines.unwrap_or(200)),
                    ReadSource::RecentUnwrapped => {
                        term.recent_text_unwrapped(r.lines.unwrap_or(200))
                    }
                };
                let hash = orch_proto::api::text_hash(&text);
                Ok(json!({ "pane": pane.id, "text": text, "hash": hash }))
            }
            Request::Send(s) => {
                let pane = self.find(&s.pane)?;
                // Held until the last byte (the Enter after its delay) is written: a sleep
                // waits for it instead of inspecting a pane that is still being typed into.
                let _op = self.admit_op(&pane.id)?;
                let enter_delay = send_enter_delay(pane.kind().as_deref(), &s.text);
                if pane.exit_code().is_some() {
                    return Err(err("exited", "pane has exited"));
                }
                let full = || err("input_full", "the program is not reading its input");
                if let Some(expect) = &s.expect {
                    // Check and send under the terminal lock: the screen can't change in between.
                    let mut term = pane.term.lock().unwrap();
                    let now =
                        orch_proto::api::text_hash(&term.recent_text(s.expect_lines.unwrap_or(60)));
                    if &now != expect {
                        return Err(err("changed", "the pane's screen changed: not sent"));
                    }
                    let mut answered = self.answered.lock().unwrap();
                    answered.retain(|_, (_, t)| t.elapsed() < ANSWERED_FOR);
                    if answered.get(&pane.id).is_some_and(|(h, _)| h == expect) {
                        return Err(err("answered", "this screen was already answered"));
                    }
                    if !s.text.is_empty() && !pane.write(s.text.clone().into_bytes()) {
                        return Err(full());
                    }
                    answered.insert(pane.id.clone(), (expect.clone(), Instant::now()));
                } else if !s.text.is_empty() && !pane.write(s.text.into_bytes()) {
                    return Err(full());
                }
                crate::fault::pause_at("send_pause_ms").await;
                if s.enter {
                    // A separate, later CR is an Enter key press, not part of a paste. Codex's
                    // paste-burst detection swallowed a CR sent 60 ms after the text.
                    tokio::time::sleep(enter_delay).await;
                    if !pane.write(b"\r".to_vec()) {
                        return Err(full());
                    }
                }
                Ok(json!({ "pane": pane.id }))
            }
            Request::AutoContinue { pane, on } => {
                let id = self.find(&pane)?.id.clone();
                let on = crate::limits::auto_continue(&id, on);
                let _ = self.ui_events.send(crate::ui::UiEvent::Panes);
                Ok(json!({ "pane": id, "auto_continue": on }))
            }
            Request::Kill { pane } => {
                let id = self.find(&pane)?.id.clone();
                let _op = self.admit_op(&id)?;
                self.kill(&id).await?;
                self.unplace(&id);
                Ok(json!({ "pane": id }))
            }
            Request::StopDaemon { restart } => {
                // Not in the middle of a sleep or wake (their own records stay consistent, but
                // a half-done transition is better finished first). The flag is set and the
                // reservations are looked at under the lock `reserve` admits under: nothing
                // starts after this saw none running.
                let mut waited = 0;
                loop {
                    {
                        let t = self.transitions.lock().unwrap();
                        self.stopping_soon.store(true, Ordering::SeqCst);
                        if t.is_empty() {
                            break;
                        }
                    }
                    if waited >= 200 {
                        self.stopping_soon.store(false, Ordering::SeqCst);
                        return Err(err(
                            "ws_transition",
                            "a workspace is going to sleep or waking; try again",
                        ));
                    }
                    waited += 1;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                // Saved while every pane still runs, before anything stops: if saving fails,
                // nothing is killed and the caller hears why.
                if restart {
                    let saved = match self.restore_path.get() {
                        Some(path) => self.save_layout(path),
                        None => Err(std::io::Error::other("no place to save the layout")),
                    };
                    if let Err(e) = saved {
                        // orchd keeps running: sleeps and wakes are allowed again.
                        self.stopping_soon.store(false, Ordering::SeqCst);
                        return Err(err("save_failed", format!("saving the layout failed: {e}")));
                    }
                } else {
                    // "End everything": the next orchd starts empty. Sleeping workspaces live in
                    // their own record (sleepstore.rs), which this leaves alone.
                    self.autosave.forget();
                }
                self.shutdown.notify_one();
                Ok(json!({ "stopping": true }))
            }
            Request::RegisterAgent(r) => {
                self.name_free_for(&r)?;
                if let Some(id) = r.pane.as_deref().and_then(|p| p.strip_prefix("orch:")) {
                    if let Ok(p) = self.find(id) {
                        p.set_kind(&r.kind);
                        if r.instance.as_deref().is_some_and(|i| i.starts_with("mcp:")) {
                            self.bus.task_register_mcp(&p.id).map_err(bus_err)?;
                        }
                        if let Some(id) = r
                            .instance
                            .as_deref()
                            .and_then(|s| s.strip_prefix(&format!("{}-session:", r.kind)))
                        {
                            if r.kind != "codex" {
                                p.remember_session(&r.kind, id);
                            }
                        }
                    }
                }
                let row = self.bus.register(&r).map_err(bus_err)?;
                Ok(serde_json::to_value(row).unwrap())
            }
            Request::SetStatus { name, status, text } => {
                let row = self
                    .bus
                    .set_status(&name, &status, text.as_deref())
                    .map_err(bus_err)?;
                Ok(serde_json::to_value(row).unwrap())
            }
            Request::ListAgents {} => {
                let rows = self.agent_rows().map_err(bus_err)?;
                Ok(json!({ "agents": rows }))
            }
            Request::SendMessage(m) => {
                if m.wake && orch_proto::api::normalize_name(&m.to) == "all" {
                    return Err(err(
                        "bad_request",
                        "--wake is for one agent: a message to all never wakes every workspace (send without --wake)",
                    ));
                }
                let row = self
                    .bus
                    .send(&m.from, &m.to, "msg", &m.text, m.thread.as_deref(), None)
                    .map_err(bus_err)?;
                self.bus.touch(&row.from);
                let mut v = serde_json::to_value(&row).unwrap();
                // After the message is stored: the wake note then counts it as unread.
                if m.wake {
                    let pane = self
                        .bus
                        .agent(&row.to)
                        .map_err(bus_err)?
                        .and_then(|a| a.pane)
                        .and_then(|p| p.strip_prefix("orch:").map(str::to_string));
                    let ws = pane.and_then(|p| {
                        self.session()
                            .sleeping
                            .iter()
                            .find(|s| s.workspace.tabs.iter().any(|t| t.root.contains(&p)))
                            .map(|s| s.workspace.id.clone())
                    });
                    if let Some(ws) = ws {
                        self.wake_into(&mut v, &ws).await;
                    }
                }
                Ok(v)
            }
            Request::Inbox {
                name,
                wait_ms,
                delivered,
            } => {
                let wait = Duration::from_millis(wait_ms.unwrap_or(0).min(3_600_000));
                let rows = self
                    .bus
                    .inbox_after(&name, &delivered, wait)
                    .await
                    .map_err(bus_err)?;
                Ok(json!({ "messages": rows }))
            }
            Request::Ack { name, ids } => {
                let n = self.bus.ack(&name, &ids).map_err(bus_err)?;
                Ok(json!({ "acked": n }))
            }
            Request::Log { after, limit, .. } => {
                let rows = self
                    .bus
                    .log(after, limit.unwrap_or(50).min(1000))
                    .map_err(bus_err)?;
                Ok(json!({ "messages": rows }))
            }
            Request::Ask {
                from,
                text,
                options,
            } => {
                let q = self.bus.ask(&from, &text, &options).map_err(bus_err)?;
                let _ = self
                    .bus
                    .set_status(&q.from, "blocked", Some("waiting for Murat"));
                Ok(serde_json::to_value(q).unwrap())
            }
            Request::AskWait { id, wait_ms } => {
                let wait = Duration::from_millis(wait_ms.unwrap_or(0).min(3_600_000));
                let q = self.bus.ask_wait(id, wait).await.map_err(bus_err)?;
                // Lets the asker mark the answer received once it really got it.
                let answer_message = self.bus.answer_message(id).map_err(bus_err)?;
                let mut v = serde_json::to_value(q).unwrap();
                v["answer_message"] = json!(answer_message);
                Ok(v)
            }
            Request::Answer { id, answer, by } => {
                if self.bus.question(id).map_err(bus_err)?.is_none() {
                    return Err(err("no_question", format!("no question #{id}")));
                }
                let (won, q) = self.bus.answer(id, &answer, &by).map_err(bus_err)?;
                if q.state == "expired" {
                    return Err(err("no_question", format!("question #{id} expired")));
                }

                if won {
                    let _ = self.bus.set_status(&q.from, "working", Some("answered"));
                }
                Ok(json!({ "won": won, "question": q }))
            }
            Request::ListQuestions { all } => {
                self.expire_questions().map_err(bus_err)?;
                let rows = self.bus.questions(all).map_err(bus_err)?;
                Ok(json!({ "questions": rows }))
            }
            Request::CloseQuestion { id } => match self.bus.close_question(id).map_err(bus_err)? {
                Some((true, q)) => Ok(json!({ "question": q })),
                Some((false, q)) if q.state == "answered" => {
                    Err(err("answered", format!("question #{id} already answered")))
                }
                _ => Err(err("no_question", format!("question #{id} is gone"))),
            },
            Request::Subscribe {}
            | Request::Attach(_)
            | Request::Input { .. }
            | Request::Resize { .. }
            | Request::Takeover {}
            | Request::Resnapshot {} => Err(err("bad_request", "only valid on an attach stream")),
        }
    }
}

pub async fn serve(listener: UnixListener, daemon: Arc<Daemon>) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let d = Arc::clone(&daemon);
                tokio::spawn(async move {
                    if let Err(e) = connection(stream, d).await {
                        if e.kind() != std::io::ErrorKind::BrokenPipe {
                            eprintln!("orchd: connection: {e}");
                        }
                    }
                });
            }
            Err(e) => {
                eprintln!("orchd: accept: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

async fn connection(stream: UnixStream, daemon: Arc<Daemon>) -> std::io::Result<()> {
    // Same user only (the socket is 0600 too; this also covers a widened directory).
    let uid = unsafe { libc::getuid() };
    let cred = stream.peer_cred().ok();
    if cred.map(|c| c.uid()) != Some(uid) {
        return Ok(());
    }
    let peer = cred
        .and_then(|c| c.pid())
        .and_then(|p| u32::try_from(p).ok())
        .unwrap_or(0);
    let (r, w) = stream.into_split();
    let mut reader = FrameReader::new(Box::new(r));
    let mut writer = FrameWriter::new(Box::new(w));
    while let Some(frame) = reader.next().await? {
        let req: Request = match serde_json::from_value(frame.body) {
            Ok(r) => bind_reporter(r, peer),
            Err(e) => {
                reply(
                    &mut writer,
                    &frame.id,
                    Err(err("bad_request", e.to_string())),
                )
                .await?;
                continue;
            }
        };
        if let Request::Attach(a) = req {
            // A viewer arriving stops an automatic sleep that has not committed, and is refused
            // during any other transition of its workspace.
            let pane = match daemon
                .find(&a.pane)
                .and_then(|p| daemon.admit(&p.id).map(|_| p))
            {
                Ok(p) => p,
                Err(e) => {
                    reply(&mut writer, &frame.id, Err(e)).await?;
                    continue;
                }
            };
            return attach(pane, a, frame.id, reader, writer).await;
        }
        if let Request::Subscribe {} = req {
            return crate::ui::subscribe(&daemon, frame.id, reader, writer).await;
        }
        if let Request::Log {
            after,
            limit,
            follow: true,
        } = req
        {
            return follow_log(&daemon, after, limit, frame.id, reader, writer).await;
        }
        // A long request (inbox/ask wait) ends when the client goes away.
        let result = tokio::select! {
            r = daemon.handle(req) => r,
            next = reader.next() => match next {
                Ok(None) | Err(_) => return Ok(()),
                Ok(Some(_)) => Err(err("busy", "one request at a time per connection")),
            },
        };
        reply(&mut writer, &frame.id, result).await?;
    }
    Ok(())
}

async fn reply(
    writer: &mut FrameWriter,
    id: &str,
    result: Result<Value, ApiError>,
) -> std::io::Result<()> {
    let body = match result {
        Ok(v) => json!({ "result": v }),
        Err(e) => json!({ "error": { "code": e.code, "message": e.message } }),
    };
    writer.send_body(id, body).await
}

/// `msg.log` with follow: backlog, then every new timeline row until the client hangs up.
async fn follow_log(
    daemon: &Daemon,
    after: Option<i64>,
    limit: Option<usize>,
    id: String,
    mut reader: FrameReader,
    mut writer: FrameWriter,
) -> std::io::Result<()> {
    let mut rx = daemon.bus.subscribe(); // before the backlog query: nothing slips between
    let backlog = daemon
        .bus
        .log(after, limit.unwrap_or(30).min(1000))
        .unwrap_or_default();
    let mut last = after.unwrap_or(0);
    writer
        .send_body(&id, json!({ "result": { "following": true } }))
        .await?;
    for row in backlog {
        last = last.max(row.id);
        writer
            .send_body(&id, stream_body(&Stream::Timeline { row }))
            .await?;
    }
    loop {
        tokio::select! {
            f = reader.next() => if f?.is_none() { return Ok(()) },
            ev = rx.recv() => match ev {
                // Events are only hints: always send the ordered rows after the last one sent,
                // so a commit that is published late is never skipped.
                Ok(BusEvent::Message(_)) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    for row in daemon.bus.log(Some(last), 1000).unwrap_or_default() {
                        last = last.max(row.id);
                        writer.send_body(&id, stream_body(&Stream::Timeline { row })).await?;
                    }
                }
                Ok(_) => {}
                Err(_) => return Ok(()),
            },
        }
    }
}

/// Wake idle agents: when a message or answer arrives for an agent, type a one-line notice
/// into its pane — but only when it is provably safe (phase-2 review):
/// 1. its bus status is idle or unknown, and is atomically switched to working (a newer
///    working/blocked status is never overwritten),
/// 2. the pane itself says idle right before typing (orch pane: screen detection; herdr pane:
///    herdr's own agent_status), so nothing is typed into a permission prompt or a shell,
/// 3. Enter is pressed only if the text got in AND the pane still is not blocked.
///
/// Claude agents also get their messages via the Stop hook; Codex has no hooks, so this is
/// its delivery path while idle.
pub fn start_nudger(daemon: Arc<Daemon>) {
    let mut rx = daemon.bus.subscribe();
    tokio::spawn(async move {
        loop {
            let m = match rx.recv().await {
                Ok(BusEvent::Message(m)) => m,
                Ok(_) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => return,
            };
            if !matches!(m.kind.as_str(), "msg" | "answer") || m.to == orch_proto::api::HUMAN {
                continue;
            }
            let Ok(Some(agent)) = daemon.bus.agent(&m.to) else {
                continue;
            };
            let Some(pane) = agent.pane.clone() else {
                continue;
            };
            let what = if m.kind == "answer" {
                "answer"
            } else {
                "message"
            };
            let notice = format!(
                "[orch] new {what} from {} - call the orch read_inbox tool",
                m.from
            );
            let d = Arc::clone(&daemon);
            tokio::spawn(async move { nudge(&d, &agent.name, &pane, &notice).await });
        }
    });
}

/// Pane-side readiness: `Some(true)` idle, `Some(false)` busy/blocked/gone, `None` unknown.
async fn pane_idle(daemon: &Daemon, pane: &str) -> Option<bool> {
    if let Some(id) = pane.strip_prefix("orch:") {
        let p = daemon.find(id).ok()?;
        return Some(p.detect() == crate::detect::Detected::Idle);
    }
    if let Some(id) = pane.strip_prefix("herdr:") {
        let herdr = std::env::var("ORCH_HERDR").unwrap_or_else(|_| "herdr".into());
        let out = tokio::process::Command::new(&herdr)
            .args(["agent", "get", id])
            .output()
            .await
            .ok()?;
        let v: Value = serde_json::from_slice(&out.stdout).ok()?;
        let status = v["result"]["agent"]["agent_status"].as_str()?;
        return Some(status == "idle");
    }
    None
}

async fn nudge(daemon: &Daemon, agent: &str, pane: &str, text: &str) {
    let _gate = daemon.task_gate.lock().await;
    if pane
        .strip_prefix("orch:")
        .is_some_and(|id| daemon.in_transition(id))
    {
        return;
    }
    if pane_idle(daemon, pane).await != Some(true) {
        return;
    }
    let claimed = daemon.bus.set_status_if(
        agent,
        Some(&["idle", "unknown"]),
        "working",
        Some("nudged by orch"),
    );
    if !matches!(claimed, Ok(Some(_))) {
        return;
    }
    if let Some(id) = pane.strip_prefix("orch:") {
        let Ok(p) = daemon.find(id) else { return };
        if !p.write(text.as_bytes().to_vec()) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(ENTER_DELAY_MS)).await;
        // Fail closed: Enter only while the agent still shows its idle prompt.
        if p.detect() != crate::detect::Detected::Idle {
            return;
        }
        p.write(b"\r".to_vec());
    } else if let Some(id) = pane.strip_prefix("herdr:") {
        let herdr = std::env::var("ORCH_HERDR").unwrap_or_else(|_| "herdr".into());
        let typed = tokio::process::Command::new(&herdr)
            .args(["pane", "send-text", id, text])
            .output()
            .await
            .is_ok_and(|o| o.status.success());
        if !typed {
            return;
        }
        tokio::time::sleep(Duration::from_millis(ENTER_DELAY_MS)).await;
        // Fail closed: Enter only if herdr still reports the agent idle.
        if pane_idle(daemon, pane).await != Some(true) {
            return;
        }
        let _ = tokio::process::Command::new(&herdr)
            .args(["pane", "send-keys", id, "Enter"])
            .output()
            .await;
    }
}

fn stream_body(s: &Stream) -> Value {
    serde_json::to_value(s).unwrap()
}

/// Attach stream: snapshot, then diffs at most every FRAME_INTERVAL, latest state wins.
async fn attach(
    pane: Arc<Pane>,
    req: AttachPane,
    id: String,
    mut reader: FrameReader,
    mut writer: FrameWriter,
) -> std::io::Result<()> {
    let take = match req.mode {
        AttachMode::Auto => None,
        AttachMode::Control => Some(true),
        AttachMode::Observe => Some(false),
    };
    // Subscribe before registering, so no controller change can slip in unnoticed.
    let mut ctrl_rx = pane.subscribe_controller();
    let (client, mut role) = pane.attach(take);
    let result = attach_loop(
        &pane,
        &req,
        &id,
        client,
        &mut role,
        &mut ctrl_rx,
        &mut reader,
        &mut writer,
    )
    .await;
    pane.detach(client);
    result
}

#[allow(clippy::too_many_arguments)]
async fn attach_loop(
    pane: &Arc<Pane>,
    req: &AttachPane,
    id: &str,
    client: u64,
    role: &mut Role,
    ctrl_rx: &mut tokio::sync::watch::Receiver<Option<u64>>,
    reader: &mut FrameReader,
    writer: &mut FrameWriter,
) -> std::io::Result<()> {
    if *role == Role::Controller {
        pane.resize_for(client, req.rows, req.cols);
    }
    writer
        .send_body(
            id,
            json!({ "result": { "pane": pane.info(), "role": role } }),
        )
        .await?;
    let mut renderer = Renderer::new(req.rows, req.cols);
    let mut rev_rx = pane.subscribe_rev();
    let mut exit_rx = pane.subscribe_exit();
    // Reconcile: another client may have taken over while we were replying.
    let current = if *ctrl_rx.borrow_and_update() == Some(client) {
        Role::Controller
    } else {
        Role::Observer
    };
    if current != *role {
        *role = current;
        writer
            .send_body(id, stream_body(&Stream::Role { role: current }))
            .await?;
    }
    // (revision, alternate-screen flag last sent)
    let mut seq: (u64, Option<bool>) = (0, None);
    let mut dirty = true;
    let mut last_sent = Instant::now() - FRAME_INTERVAL;
    loop {
        if exit_rx.borrow().is_some() {
            send_frame(pane, &mut renderer, &mut seq, id, writer).await?;
            let code = exit_rx.borrow().flatten();
            writer
                .send_body(id, stream_body(&Stream::Exit { code }))
                .await?;
            return Ok(());
        }
        let next_frame = last_sent + FRAME_INTERVAL;
        tokio::select! {
            frame = reader.next() => {
                let Some(frame) = frame? else { return Ok(()) };
                match serde_json::from_value::<Request>(frame.body) {
                    Ok(Request::Input { data_b64 }) => {
                        if pane.is_controller(client) {
                            if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data_b64) {
                                // Over budget = the program is not reading; drop the keys.
                                let _ = pane.write(bytes);
                            }
                        }
                    }
                    Ok(Request::Resize { rows, cols }) => {
                        renderer.set_view(rows, cols);
                        pane.resize_for(client, rows, cols);
                        dirty = true;
                    }
                    Ok(Request::Takeover {}) => pane.take_control(client),
                    Ok(Request::Resnapshot {}) => {
                        renderer.force_full();
                        dirty = true;
                    }
                    _ => {}
                }
            }
            r = rev_rx.changed() => {
                if r.is_err() { return Ok(()) }
                dirty = true;
            }
            _ = exit_rx.changed() => {}
            c = ctrl_rx.changed() => {
                if c.is_err() { return Ok(()) }
                let now = if *ctrl_rx.borrow() == Some(client) { Role::Controller } else { Role::Observer };
                if now != *role {
                    *role = now;
                    writer.send_body(id, stream_body(&Stream::Role { role: now })).await?;
                    if now == Role::Controller {
                        // The new controller's terminal decides the size.
                        let (rows, cols) = renderer.view();
                        pane.resize_for(client, rows, cols);
                    }
                }
            }
            _ = tokio::time::sleep_until(next_frame), if dirty => {
                send_frame(pane, &mut renderer, &mut seq, id, writer).await?;
                last_sent = Instant::now();
                dirty = false;
            }
        }
    }
}

async fn send_frame(
    pane: &Arc<Pane>,
    renderer: &mut Renderer,
    seq: &mut (u64, Option<bool>),
    id: &str,
    writer: &mut FrameWriter,
) -> std::io::Result<()> {
    let (frame, rows, cols, gen, alt) = {
        let term = pane.term.lock().unwrap();
        let gen = pane.gen();
        let (rows, cols) = term.size();
        let alt = term.screen().alternate_screen();
        (renderer.render(term.screen(), gen), rows, cols, gen, alt)
    };
    // A switch to/from the alternate screen with identical content still has to reach the
    // client (it decides what the wheel does): an empty diff carries the new flag.
    let frame = match frame {
        Some(f) => f,
        None if seq.1 != Some(alt) => crate::render::Frame {
            full: false,
            data: String::new(),
        },
        None => return Ok(()),
    };
    seq.1 = Some(alt);
    let base = if frame.full { 0 } else { seq.0 };
    seq.0 += 1;
    let s = Stream::Screen {
        gen,
        rows,
        cols,
        base,
        rev: seq.0,
        full: frame.full,
        data: frame.data,
        alt,
    };
    writer.send_body(id, stream_body(&s)).await
}

#[cfg(test)]
mod enter_delay_tests {
    use super::*;

    #[test]
    fn long_gap_is_reserved_for_codex_and_multiline_text() {
        for kind in [None, Some("claude"), Some("shell")] {
            assert_eq!(send_enter_delay(kind, "hello"), Duration::from_millis(20));
            assert_eq!(send_enter_delay(kind, ""), Duration::from_millis(20));
            assert_eq!(
                send_enter_delay(kind, "one\ntwo"),
                Duration::from_millis(250)
            );
            assert_eq!(
                send_enter_delay(kind, "one\rtwo"),
                Duration::from_millis(250)
            );
        }
        assert_eq!(
            send_enter_delay(Some("codex"), "hello"),
            Duration::from_millis(250)
        );
    }
}

#[cfg(test)]
mod session_report_tests {
    use super::*;
    #[tokio::test]
    async fn session_reports_require_a_dedicated_client_and_its_own_process_tree() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("orch-session-report-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("codex");
        std::fs::write(&bin, "#!/bin/sh\nsleep 120\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        let d = Daemon::new(100, Arc::new(Bus::in_memory().unwrap()));
        struct Guard(Arc<Daemon>, std::path::PathBuf);
        impl Drop for Guard {
            fn drop(&mut self) {
                self.0.kill_all();
                let _ = std::fs::remove_dir_all(&self.1);
            }
        }
        let _guard = Guard(Arc::clone(&d), dir.clone());
        let mut panes = Vec::new();
        for dedicated in [true, true, false] {
            let mut argv = vec![bin.to_string_lossy().into_owned()];
            if dedicated {
                argv.push("--no-daemon".into());
            }
            argv.extend(["--model".into(), "kept".into()]);
            let p = d
                .new_pane(NewPane {
                    argv,
                    cwd: Some(dir.to_string_lossy().into_owned()),
                    env: Some(vec![("HOME".into(), dir.to_string_lossy().into_owned())]),
                    ..Default::default()
                })
                .unwrap();
            d.place_new_pane(&p.info()).unwrap();
            panes.push(p);
        }
        let ids = [
            "11111111-1111-4111-8111-111111111111",
            "22222222-2222-4222-8222-222222222222",
        ];
        let req = |n: usize, pid: u32, id: &str| Request::ReportSession {
            pane: panes[n].id.clone(),
            reporter_pid: pid,
            session_id: id.into(),
        };
        assert!(d
            .handle(req(0, panes[1].pid.unwrap(), ids[1]))
            .await
            .is_err());
        assert!(
            d.handle(req(2, panes[2].pid.unwrap(), ids[0]))
                .await
                .is_err(),
            "shared mode rejected even if ancestry matches"
        );
        assert!(d
            .handle(req(0, panes[0].pid.unwrap(), "invalid"))
            .await
            .is_err());
        for n in 0..2 {
            d.handle(req(n, panes[n].pid.unwrap(), ids[n]))
                .await
                .unwrap();
        }
        let saved = d.snapshot_layout();
        for n in 0..2 {
            let p = &saved.panes[&panes[n].id];
            assert_eq!(p.session_id.as_deref(), Some(ids[n]));
            assert_eq!(
                crate::restore::restart_spec(p).0[1..],
                ["resume", ids[n], "--no-daemon", "--model", "kept"]
            );
        }
    }
}

#[cfg(test)]
mod background_report_tests {
    use super::*;
    use orch_proto::api::{BackgroundOp, BackgroundTask, PaneBackground};

    #[tokio::test]
    async fn background_reports_come_from_the_panes_own_process_tree() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("orch-bg-report-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["claude", "codex"] {
            let bin = dir.join(name);
            // An agent idle at its prompt.
            let script =
                "#!/bin/sh\nprintf 'Done\\n⏵⏵ auto mode on (shift+tab to cycle)\\n'\nsleep 120\n";
            std::fs::write(&bin, script).unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let d = Daemon::new(100, Arc::new(Bus::in_memory().unwrap()));
        struct Guard(Arc<Daemon>, std::path::PathBuf);
        impl Drop for Guard {
            fn drop(&mut self) {
                self.0.kill_all();
                let _ = std::fs::remove_dir_all(&self.1);
            }
        }
        let _guard = Guard(Arc::clone(&d), dir.clone());
        let pane = |argv: &[&str]| {
            let mut v = vec![dir.join(argv[0]).to_string_lossy().into_owned()];
            v.extend(argv[1..].iter().map(|s| s.to_string()));
            d.new_pane(NewPane {
                argv: v,
                cwd: Some(dir.to_string_lossy().into_owned()),
                env: Some(vec![("HOME".into(), dir.to_string_lossy().into_owned())]),
                ..Default::default()
            })
            .unwrap()
        };
        let claude = pane(&["claude"]);
        let other = pane(&["claude"]);
        let shared_codex = pane(&["codex"]);
        let codex = pane(&["codex", "--no-daemon"]);
        let start = |p: &Pane, pid: u32, agent: &str| {
            Request::PaneBackground(PaneBackground {
                pane: format!("orch:{}", p.id),
                reporter_pid: pid,
                agent: agent.into(),
                session: "s1".into(),
                at_ms: None,
                op: BackgroundOp::Start {
                    task: BackgroundTask {
                        id: "a1".into(),
                        kind: "subagent".into(),
                        label: "Explore".into(),
                        since_ms: 0,
                    },
                },
            })
        };
        // Another pane's process, or this test (not under any pane): refused, nothing kept.
        for pid in [other.pid.unwrap(), std::process::id()] {
            let e = d.handle(start(&claude, pid, "claude")).await.unwrap_err();
            assert_eq!(e.code, "background_origin");
        }
        assert!(claude.background().is_empty());
        for _ in 0..200 {
            if claude.detect() == crate::detect::Detected::Idle {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(claude.detect(), crate::detect::Detected::Idle);
        assert!(!d.snapshot_layout().panes[&claude.id].was_working);
        let mut ui = d.ui_events.subscribe();
        let v = d
            .handle(start(&claude, claude.pid.unwrap(), "claude"))
            .await
            .unwrap();
        assert_eq!(v["tasks"], 1);
        assert_eq!(claude.info().background[0].label, "Explore");
        // Stream subscribers get fresh panes and agent rows.
        let mut got = Vec::new();
        while let Ok(e) = ui.try_recv() {
            got.push(format!("{e:?}"));
        }
        assert!(got.contains(&"Panes".to_string()) && got.contains(&"Agents".to_string()));
        // The sleep's last check before the kill sees it.
        let late = d.background_in(std::slice::from_ref(&claude.id));
        assert_eq!(late.len(), 1);
        assert!(late[0].contains("1 background task running (subagent Explore)"));
        assert!(d.background_in(std::slice::from_ref(&other.id)).is_empty());
        // Idle with background work: a restart treats it as working (it gets the note).
        assert!(d.snapshot_layout().panes[&claude.id].was_working);
        // Codex: only a dedicated client, whatever the report claims to be.
        for agent in ["codex", "claude"] {
            let e = d
                .handle(start(&shared_codex, shared_codex.pid.unwrap(), agent))
                .await
                .unwrap_err();
            assert_eq!(e.code, "background_origin", "{agent}");
        }
        assert!(d
            .handle(start(&codex, other.pid.unwrap(), "codex"))
            .await
            .is_err());
        d.handle(start(&codex, codex.pid.unwrap(), "codex"))
            .await
            .unwrap();
        assert_eq!(codex.background().len(), 1);
        // The pane's agents list carries it too.
        d.bus
            .register(&orch_proto::api::RegisterAgent {
                kind: "claude".into(),
                pane: Some(format!("orch:{}", claude.id)),
                name: Some("x-claude".into()),
                cwd: None,
                instance: None,
            })
            .unwrap();
        let rows = d.agent_rows().unwrap();
        assert_eq!(rows[0].background.len(), 1);
        // Gone with the program.
        claude.kill();
        let mut exit = claude.subscribe_exit();
        let _ = tokio::time::timeout(Duration::from_secs(5), exit.wait_for(|e| e.is_some())).await;
        assert!(claude.info().background.is_empty());
        assert!(d
            .handle(start(&claude, claude.pid.unwrap(), "claude"))
            .await
            .is_err());
    }

    /// The children of `pid` (from /proc).
    fn children(pid: u32) -> Vec<u32> {
        std::fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
            .filter(|c| {
                std::fs::read_to_string(format!("/proc/{c}/stat"))
                    .ok()
                    .and_then(|s| {
                        let (_, rest) = s.rsplit_once(')')?;
                        rest.split_whitespace().nth(1)?.parse::<u32>().ok()
                    })
                    == Some(pid)
            })
            .collect()
    }

    fn argv0(pid: u32) -> String {
        let c = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        String::from_utf8_lossy(c.split(|b| *b == 0).next().unwrap_or_default()).into_owned()
    }

    /// The reporter's own ancestors decide, not other processes in the pane: one pane runs a
    /// shared Codex, a dedicated Codex and a plain process side by side.
    #[tokio::test]
    async fn the_reporters_own_ancestors_decide_codex_or_not() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("orch-bg-branch-{}", std::process::id()));
        for side in ["shared", "dedicated"] {
            std::fs::create_dir_all(dir.join(side)).unwrap();
            // A real executable named codex (a copy of sh).
            std::fs::copy("/bin/sh", dir.join(side).join("codex")).unwrap();
            std::fs::set_permissions(
                dir.join(side).join("codex"),
                std::fs::Permissions::from_mode(0o700),
            )
            .unwrap();
        }
        let d = Daemon::new(100, Arc::new(Bus::in_memory().unwrap()));
        struct Guard(Arc<Daemon>, std::path::PathBuf);
        impl Drop for Guard {
            fn drop(&mut self) {
                self.0.kill_all();
                let _ = std::fs::remove_dir_all(&self.1);
            }
        }
        let _guard = Guard(Arc::clone(&d), dir.clone());
        let script = format!(
            "{s} -c 'sleep 120 & wait' & {d} -c 'sleep 120 & wait' --no-daemon & sleep 120 & wait",
            s = dir.join("shared/codex").display(),
            d = dir.join("dedicated/codex").display(),
        );
        let p = d
            .new_pane(NewPane {
                argv: vec!["sh".into(), "-c".into(), script],
                cwd: Some(dir.to_string_lossy().into_owned()),
                ..Default::default()
            })
            .unwrap();
        let root = p.pid.unwrap();
        // (shared codex's child, dedicated codex's child, the plain sibling)
        let mut found = None;
        for _ in 0..200 {
            let kids = children(root);
            let under = |side: &str| {
                kids.iter()
                    .find(|k| argv0(**k).ends_with(&format!("{side}/codex")))
                    .and_then(|k| children(*k).first().copied())
            };
            let plain = kids.iter().find(|k| argv0(**k) == "sleep").copied();
            if let (Some(a), Some(b), Some(c)) = (under("shared"), under("dedicated"), plain) {
                found = Some((a, b, c));
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let (in_shared, in_dedicated, plain) = found.expect("the processes started");
        assert_eq!(reporter(&p, plain), Some(Reporter::Other));
        assert_eq!(
            reporter(&p, in_shared),
            Some(Reporter::Codex { dedicated: false })
        );
        assert_eq!(
            reporter(&p, in_dedicated),
            Some(Reporter::Codex { dedicated: true })
        );
        assert_eq!(reporter(&p, std::process::id()), None);
        let report = |pid: u32, agent: &str| {
            Request::PaneBackground(PaneBackground {
                pane: p.id.clone(),
                reporter_pid: pid,
                agent: agent.into(),
                session: String::new(),
                at_ms: None,
                op: BackgroundOp::Clear {},
            })
        };
        // A Claude hook beside an unrelated shared Codex: accepted.
        d.handle(report(plain, "claude")).await.unwrap();
        // That branch claiming Codex is not satisfied by the dedicated Codex elsewhere.
        assert!(d.handle(report(plain, "codex")).await.is_err());
        // Under the shared Codex: refused, whatever it claims; under the dedicated one: fine.
        for agent in ["codex", "claude"] {
            assert!(d.handle(report(in_shared, agent)).await.is_err());
        }
        d.handle(report(in_dedicated, "codex")).await.unwrap();
    }
}

#[cfg(test)]
mod agent_list_tests {
    use super::*;
    use orch_proto::api::RegisterAgent;

    #[tokio::test]
    async fn long_unseen_agents_are_left_out_of_lists_but_stay_in_the_bus() {
        let d = Daemon::new(100, Arc::new(Bus::in_memory().unwrap()));
        struct Guard(Arc<Daemon>);
        impl Drop for Guard {
            fn drop(&mut self) {
                self.0.kill_all();
            }
        }
        let _guard = Guard(Arc::clone(&d));
        let pane = d
            .new_pane(NewPane {
                argv: vec!["sleep".into(), "120".into()],
                ..Default::default()
            })
            .unwrap();
        let day = 24 * 3600 * 1000;
        let now = crate::bus::now_ms();
        let register = |name: &str, pane: Option<String>| {
            d.bus
                .register(&RegisterAgent {
                    kind: "shell".into(),
                    pane,
                    name: Some(name.into()),
                    cwd: None,
                    instance: None,
                })
                .unwrap();
        };
        let seen = |name: &str, ms: i64| {
            d.bus
                .db
                .lock()
                .unwrap()
                .execute(
                    "UPDATE agents SET last_seen = ?2 WHERE name = ?1",
                    rusqlite::params![name, ms],
                )
                .unwrap();
        };
        for (name, pane, age) in [
            ("a-old", None, 7 * day + 1),
            ("b-week", None, 7 * day),
            ("c-live", Some(format!("orch:{}", pane.id)), 30 * day),
            ("d-gone", Some("orch:p999".to_string()), 30 * day),
            ("e-herdr", Some("herdr:w1:p1".to_string()), 30 * day),
        ] {
            register(name, pane);
            seen(name, now - age);
        }
        let listed = || -> Vec<String> {
            let rows = d.agent_rows_at(now).unwrap();
            rows.into_iter().map(|a| a.name).collect()
        };
        assert_eq!(listed(), ["b-week", "c-live", "e-herdr"]);
        assert_eq!(d.bus.agents().unwrap().len(), 5);
        // A hidden agent still gets mail: it is unread in its inbox when it registers again,
        // and it is listed under its name.
        let mail = d
            .bus
            .send("murat", "a-old", "msg", "hi", None, None)
            .unwrap();
        register("a-old", None);
        let inbox = d.bus.inbox("a-old").unwrap();
        assert!(inbox.iter().any(|m| m.id == mail.id));
        assert_eq!(listed(), ["a-old", "b-week", "c-live", "e-herdr"]);
    }
}

#[cfg(test)]
mod reporter_tests {
    use super::*;
    use orch_proto::api::{BackgroundOp, PaneBackground};

    /// The claimed pid is replaced by the connection's peer; other requests are untouched.
    #[test]
    fn reports_carry_the_socket_peer_not_the_claimed_pid() {
        let r = bind_reporter(
            Request::PaneBackground(PaneBackground {
                pane: "p1".into(),
                reporter_pid: 4242,
                agent: "claude".into(),
                session: String::new(),
                at_ms: None,
                op: BackgroundOp::Clear {},
            }),
            77,
        );
        let Request::PaneBackground(b) = r else {
            panic!()
        };
        assert_eq!(b.reporter_pid, 77);
        let r = bind_reporter(
            Request::ReportSession {
                pane: "p1".into(),
                session_id: "x".into(),
                reporter_pid: 4242,
            },
            0,
        );
        assert!(matches!(
            r,
            Request::ReportSession {
                reporter_pid: 0,
                ..
            }
        ));
        assert_eq!(bind_reporter(Request::Ping {}, 1), Request::Ping {});
        // An unknown peer (0) is in no pane's tree.
        assert!(!crate::conversation::descendant(
            std::path::Path::new("/proc"),
            std::process::id(),
            0
        ));
    }
}
