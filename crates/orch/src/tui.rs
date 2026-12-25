//! `orch` — the full-screen workspace TUI (the herdr replacement).
//!
//! Layout and agent state live in orchd; this client renders them. Every pane shown here is an
//! attach stream (the same row-diff sync as `orch attach`) fed into a local vt100 screen, so
//! switching tabs is instant (views stay attached) and a slow link never builds a backlog.
//!
//! Keys: prefix (Ctrl-b, or $ORCH_PREFIX) then a command key; `prefix ?` shows them all.

use crate::watch::STALE_MS;
use crate::{client_env, Connector};
use anyhow::{anyhow, Result};
use base64::Engine as _;
use orch_proto::api::{
    AgentRow, AttachMode, AttachPane, Event, MessageRow, PaneInfo, QuestionRow, ReadPane,
    ReadSource, Request, Role, SendMessage, Snapshot, Spawn, Stream, UiOp, HUMAN,
};
use orch_proto::client::reply_result;
use orch_proto::layout::{neighbor, Dir, Rect as LRect, Session, Toward};
use ratatui::backend::CrosstermBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Widget, Wrap};
use ratatui::Terminal;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::mpsc;

const SIDEBAR_W: u16 = 28;
const MAX_VIEWS: usize = 24;

enum Msg {
    Snapshot(Box<Snapshot>),
    Event(Box<Event>),
    EventsClosed(String),
    Frame {
        pane: String,
        stream: Stream,
    },
    AttachFailed {
        pane: String,
        error: String,
    },
    Keys(Vec<u8>),
    /// Escape-timeout: treat a lone pending ESC as the Escape key.
    KeysFlush,
    Reply {
        what: String,
        result: Result<Value, String>,
    },
    /// orchd stopped for a restart: start this TUI again (which starts the new orchd).
    Restart,
    /// Scrollback text of a pane (for scrolling up in a shell).
    History {
        pane: String,
        text: Result<String, String>,
    },
}

/// Scrolled back in a pane: its history (from orchd's scrollback) is shown instead of the live
/// screen until scrolled down to the end, tapped or typed into.
struct Scroll {
    pane: String,
    /// None while the history is being fetched.
    lines: Option<Vec<String>>,
    /// Lines above the bottom.
    offset: usize,
}

/// What a close confirmation closes (ids; names are looked up when drawing).
#[derive(Clone)]
enum Closing {
    Pane(String),
    /// (workspace id, tab id): ids, not positions — another client may close a tab meanwhile.
    Tab(String, String),
    Workspace(String),
    /// Stop orchd (every pane dies) and come back on a fresh one (the installed version).
    Daemon,
    /// Put a workspace to sleep (id); with the reason when orchd refused it as busy and
    /// the confirmation forces it.
    Sleep(String, Option<String>),
}

/// The action rows of the workspace list.
#[derive(Clone, Copy)]
enum WsAction {
    NewWorkspace,
    NewTab,
    NewAgent,
    CloseTab,
    CloseWorkspace,
    SleepWorkspace,
    RestartDaemon,
}

const CLOSE_YES: &str = " Yes (y) ";
const CLOSE_NO: &str = " Cancel (n) ";

/// Lines one wheel step moves (the phone sends one step per three rows dragged).
const WHEEL_LINES: usize = 3;

/// Something tappable in the status bar or sidebar.
#[derive(Clone, Debug, PartialEq)]
enum Hit {
    Workspaces,
    Workspace(usize),
    Tab(usize),
    Pane(String),
    NeedsYou,
    Help,
    NewTab,
}

struct PaneView {
    parser: vt100::Parser,
    tx: mpsc::UnboundedSender<Request>,
    rev: u64,
    role: Role,
    size: (u16, u16),
    exited: Option<Option<u32>>,
    last_used: Instant,
    /// The program is on the alternate screen (from orchd; not visible in the parser).
    alt: bool,
}

#[derive(Clone)]
enum Prompt {
    NewWorkspace,
    NewAgent,
    RenameTab,
    RenameWorkspace,
    ConfirmClose(Closing),
    Answer(i64),
}

enum Mode {
    Normal,
    Help,
    Workspaces(usize),
    NeedsYou(usize),
    Comms(String),
    Prompt(Prompt, String),
}

/// What the TUI remembers between starts (`tui.json`).
#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Settings {
    /// The left sidebar is an option: only the user switches it, never the terminal width.
    sidebar: bool,
}

impl Settings {
    /// A missing, unreadable or invalid file means the defaults.
    fn load(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Temp file and rename, so a reader never sees half a file.
    fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        let result = std::fs::write(&tmp, serde_json::to_vec(self)?)
            .and_then(|()| std::fs::rename(&tmp, path));
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }
}

fn settings_path() -> Option<PathBuf> {
    settings_path_from(
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
    )
}

fn settings_path_from(xdg: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    // The XDG spec: set but empty counts as unset (it would give a path relative to here).
    let set = |v: Option<OsString>| v.filter(|v| !v.is_empty());
    let base = set(xdg)
        .map(PathBuf::from)
        .or_else(|| set(home).map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("orchtool/tui.json"))
}

struct App {
    connector: Connector,
    tx: mpsc::UnboundedSender<Msg>,
    session: Session,
    panes: HashMap<String, PaneInfo>,
    tasks: Vec<orch_proto::api::TaskRow>,
    agents: Vec<AgentRow>,
    questions: Vec<QuestionRow>,
    messages: VecDeque<MessageRow>,
    ws_id: Option<String>,
    /// Highest `Session::raised.seq` already followed (raises from before we started are ignored).
    raise_seq: u64,
    views: HashMap<String, PaneView>,
    mode: Mode,
    help_scroll: u16,
    prefix_pending: bool,
    sidebar: bool,
    /// Where the settings are kept; None = neither loaded nor saved.
    settings_path: Option<PathBuf>,
    status: Option<(String, Instant)>,
    size: (u16, u16),
    prefix: u8,
    quit: bool,
    started_ws: bool,
    /// The workspace a sleep / wake request was sent for (its reply needs it).
    sleep_req: Option<String>,
    wake_req: Option<String>,
    outer_modes: String,
    /// Bytes of an incomplete key / paste carried over to the next read.
    pending: Vec<u8>,
    /// After a split / new tab: keys are held until the op replied and the new pane's view
    /// is attached (≤ 3 s). (started, op replied)
    hold_input: Option<(Instant, bool)>,
    held: Vec<u8>,
    scroll: Option<Scroll>,
    /// Pane a mouse press was forwarded to (its release goes there too).
    mouse_down: Option<String>,
    /// orchd is being restarted: its going away is expected.
    restarting: bool,
    /// Leave the loop and exec this program again.
    restart: bool,
}

fn prefix_byte() -> u8 {
    let p = std::env::var("ORCH_PREFIX").unwrap_or_else(|_| "C-b".into());
    match p.strip_prefix("C-").and_then(|c| c.bytes().next()) {
        Some(c) if c.is_ascii_alphabetic() => c.to_ascii_lowercase() - b'a' + 1,
        _ => 0x02,
    }
}

fn prefix_name(b: u8) -> String {
    format!("Ctrl-{}", (b + b'a' - 1) as char)
}

struct RawGuard;
impl RawGuard {
    fn enter() -> Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        let g = RawGuard;
        let mut out = std::io::stdout();
        // Mouse reporting (SGR): taps and the wheel select workspaces, tabs and panes and scroll.
        out.write_all(b"\x1b[?1049h\x1b[H\x1b[2J\x1b[?1000h\x1b[?1006h")?;
        out.flush()?;
        Ok(g)
    }
}
impl Drop for RawGuard {
    fn drop(&mut self) {
        let mut out = std::io::stdout();
        let _ = out.write_all(
            b"\x1b[m\x1b[?1l\x1b>\x1b[?2004l\x1b[?9l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[0 q\x1b[?25h\x1b[?1049l",
        );
        let _ = out.flush();
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

pub async fn run(connector: Connector) -> Result<()> {
    let (tx, mut rx) = mpsc::unbounded_channel::<Msg>();
    // Event stream first: if orchd is unreachable we fail before touching the terminal.
    let mut events = connector.connect().await?;
    let id = events.next_id();
    events
        .writer
        .send_body(&id, serde_json::to_value(Request::Subscribe {})?)
        .await?;
    let first = events
        .reader
        .next()
        .await?
        .ok_or_else(|| anyhow!("orchd closed the connection"))?;
    reply_result(first.body)?;
    {
        let tx = tx.clone();
        tokio::spawn(async move {
            let (mut r, _w) = events.into_parts();
            loop {
                match r.next().await {
                    Ok(Some(f)) => match serde_json::from_value::<Stream>(f.body) {
                        Ok(Stream::Snapshot { snapshot }) => {
                            let _ = tx.send(Msg::Snapshot(snapshot));
                        }
                        Ok(Stream::Event { event }) => {
                            let _ = tx.send(Msg::Event(event));
                        }
                        _ => {}
                    },
                    Ok(None) => {
                        let _ = tx.send(Msg::EventsClosed("orchd closed the event stream".into()));
                        return;
                    }
                    Err(e) => {
                        let _ = tx.send(Msg::EventsClosed(e.to_string()));
                        return;
                    }
                }
            }
        });
    }

    let guard = RawGuard::enter()?;
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut stdin = std::io::stdin();
            let mut buf = [0u8; 4096];
            while let Ok(n) = stdin.read(&mut buf) {
                if n == 0 || tx.send(Msg::Keys(buf[..n].to_vec())).is_err() {
                    break;
                }
            }
        });
    }
    let backend = CrosstermBackend::new(std::io::stdout());
    let mut term = Terminal::new(backend)?;
    let (cols, rows) = crossterm::terminal::size().unwrap_or((120, 40));
    let mut app = App::new(connector, tx.clone(), (cols, rows), settings_path());
    let mut winch = signal(SignalKind::window_change())?;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut dirty = true;
    let mut last_minute = 0u64;
    let mut last_draw = Instant::now() - Duration::from_secs(1);
    let frame = Duration::from_millis(16);
    let result: Result<()> = loop {
        if dirty && last_draw.elapsed() >= frame {
            app.sync_views();
            app.try_release_input();
            if let Err(e) = term.draw(|f| app.draw(f)) {
                break Err(e.into());
            }
            app.apply_outer_modes();
            last_draw = Instant::now();
            dirty = false;
        }
        let wait = if dirty {
            frame.saturating_sub(last_draw.elapsed())
        } else {
            Duration::from_secs(3600)
        };
        tokio::select! {
            m = rx.recv() => {
                let Some(m) = m else { break Ok(()) };
                match app.handle(m) { Ok(changed) => dirty |= changed, Err(e) => break Err(e) }
                // Drain whatever else is queued before drawing (one frame per burst).
                while let Ok(m) = rx.try_recv() {
                    match app.handle(m) { Ok(changed) => dirty |= changed, Err(e) => return finish(guard, Err(e)) }
                }
            }
            _ = winch.recv() => {
                if let Ok((c, r)) = crossterm::terminal::size() {
                    app.size = (c, r);
                    let _ = term.autoresize();
                }
                dirty = true;
            }
            _ = tick.tick() => {
                // Redraw only for what the tick changes on screen (a flash expiring, the
                // status-bar clock's minute): an idle TUI sends nothing over SSH.
                if app.status.as_ref().is_some_and(|(_, t)| t.elapsed() > Duration::from_secs(4)) {
                    app.status = None;
                    dirty = true;
                }
                let minute = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs() / 60);
                if minute != last_minute {
                    last_minute = minute;
                    dirty = true;
                }
            }
            _ = tokio::time::sleep(wait) => {}
        }
        if app.quit {
            break Ok(());
        }
    };
    if app.restart && result.is_ok() {
        drop(guard);
        // Run again by the name we were started with (PATH lookup or the full path): after an
        // install, /proc/self/exe points at the replaced, deleted binary.
        use std::os::unix::process::CommandExt;
        let mut args = std::env::args_os();
        let argv0 = args.next().unwrap_or_else(|| "orch".into());
        let e = std::process::Command::new(argv0).args(args).exec();
        eprintln!("orch: restart failed: {e}");
        std::process::exit(1);
    }
    finish(guard, result)
}

fn finish(guard: RawGuard, result: Result<()>) -> Result<()> {
    drop(guard);
    if result.is_ok() {
        eprintln!("[orch detached — panes keep running; `orch` to come back]");
    }
    // The stdin thread is blocked in read(); leave without waiting for it.
    if let Err(e) = &result {
        eprintln!("orch: {e:#}");
        std::process::exit(1);
    }
    std::process::exit(0);
}

/// An idle agent that reported background work still running (its own mark, never plain ○).
const BACKGROUND: &str = "background";

/// The status a pane's mark shows: "idle" with background work becomes [`BACKGROUND`].
fn shown_status(info: Option<&PaneInfo>) -> Option<&str> {
    let status = info.and_then(|i| i.agent_status.as_deref());
    match status {
        Some("idle") if info.is_some_and(|i| !i.background.is_empty() || i.background_overflow) => {
            Some(BACKGROUND)
        }
        s => s,
    }
}

/// " +N" after the mark while the pane's agent has N background tasks running.
fn background_suffix(info: Option<&PaneInfo>) -> String {
    let more = if info.is_some_and(|i| i.background_overflow) {
        "…"
    } else {
        ""
    };
    match info.map_or(0, |i| i.background.len()) {
        0 if more.is_empty() => String::new(),
        n => format!(" +{n}{more}"),
    }
}

fn status_mark(status: Option<&str>) -> (&'static str, Color) {
    match status {
        Some(BACKGROUND) => ("◐", Color::Cyan),
        Some("working") => ("●", Color::Yellow),
        Some("blocked") => ("⚠", Color::Red),
        Some("idle") => ("○", Color::Green),
        Some("done") => ("✓", Color::DarkGray),
        Some("limited") => ("⏸", Color::Magenta),
        _ => (" ", Color::DarkGray),
    }
}

fn vt_color(c: vt100::Color) -> Color {
    match c {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

fn to_lrect(r: Rect) -> LRect {
    LRect {
        x: r.x,
        y: r.y,
        w: r.width,
        h: r.height,
    }
}

fn to_rect(r: LRect) -> Rect {
    Rect::new(r.x, r.y, r.w, r.h)
}

/// Draws a vt100 screen into a buffer area.
struct ScreenWidget<'a>(&'a vt100::Screen);

impl Widget for ScreenWidget<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let screen = self.0;
        let (rows, cols) = screen.size();
        for r in 0..area.height.min(rows.get()) {
            for c in 0..area.width.min(cols.get()) {
                let Some(cell) = screen.cell(r, c) else {
                    continue;
                };
                if cell.is_wide_continuation() {
                    continue;
                }
                let mut style = Style::default()
                    .fg(vt_color(cell.fgcolor()))
                    .bg(vt_color(cell.bgcolor()));
                let mut m = Modifier::empty();
                if cell.bold() {
                    m |= Modifier::BOLD;
                }
                if cell.dim() {
                    m |= Modifier::DIM;
                }
                if cell.italic() {
                    m |= Modifier::ITALIC;
                }
                if cell.underline() {
                    m |= Modifier::UNDERLINED;
                }
                if cell.inverse() {
                    m |= Modifier::REVERSED;
                }
                style = style.add_modifier(m);
                let contents = cell.contents();
                let sym = if contents.is_empty() { " " } else { contents };
                // A wide glyph in the last column would spill out of the pane.
                if cell.is_wide() && c + 1 >= area.width {
                    buf[(area.x + c, area.y + r)]
                        .set_symbol(" ")
                        .set_style(style);
                    continue;
                }
                buf[(area.x + c, area.y + r)]
                    .set_symbol(sym)
                    .set_style(style);
            }
        }
    }
}

impl App {
    fn new(
        connector: Connector,
        tx: mpsc::UnboundedSender<Msg>,
        (cols, rows): (u16, u16),
        settings_path: Option<PathBuf>,
    ) -> Self {
        let settings = settings_path
            .as_deref()
            .map(Settings::load)
            .unwrap_or_default();
        Self {
            connector,
            tx,
            session: Session::default(),
            panes: HashMap::new(),
            tasks: Vec::new(),
            agents: Vec::new(),
            questions: Vec::new(),
            messages: VecDeque::new(),
            ws_id: None,
            raise_seq: 0,
            views: HashMap::new(),
            mode: Mode::Normal,
            help_scroll: 0,
            prefix_pending: false,
            sidebar: settings.sidebar,
            settings_path,
            status: None,
            size: (cols, rows),
            prefix: prefix_byte(),
            quit: false,
            started_ws: false,
            sleep_req: None,
            wake_req: None,
            outer_modes: String::new(),
            pending: Vec::new(),
            hold_input: None,
            held: Vec::new(),
            scroll: None,
            mouse_down: None,
            restarting: false,
            restart: false,
        }
    }

    fn current_ws(&self) -> Option<&orch_proto::layout::Workspace> {
        self.ws_id
            .as_deref()
            .and_then(|id| self.session.workspace(id))
            .or_else(|| self.session.workspaces.first())
    }

    fn current_tab(&self) -> Option<&orch_proto::layout::Tab> {
        let ws = self.current_ws()?;
        ws.tabs
            .get(ws.active_tab.min(ws.tabs.len().saturating_sub(1)))
    }

    fn focused(&self) -> Option<String> {
        self.current_tab().map(|t| t.focus.clone())
    }

    fn flash(&mut self, msg: impl Into<String>) {
        self.status = Some((msg.into(), Instant::now()));
    }

    fn toggle_sidebar(&mut self) {
        self.sidebar = !self.sidebar;
        let settings = Settings {
            sidebar: self.sidebar,
        };
        let saved = match &self.settings_path {
            Some(path) => settings.save(path),
            None => Ok(()),
        };
        if let Err(e) = saved {
            self.flash(format!("sidebar setting not saved: {}", e.kind()));
        } else if self.sidebar && !self.sidebar_shown() {
            self.flash("sidebar on (shown from 60 columns)");
        }
    }

    /// Main area (right of the sidebar, above the status bar).
    fn main_area(&self) -> Rect {
        let (w, h) = self.size;
        let side = if self.sidebar_shown() { SIDEBAR_W } else { 0 };
        Rect::new(side, 0, w.saturating_sub(side), h.saturating_sub(1))
    }

    /// (pane, outer rect incl. title row) for the current tab.
    fn pane_rects(&self) -> Vec<(String, Rect)> {
        let Some(tab) = self.current_tab() else {
            return Vec::new();
        };
        let area = self.main_area();
        if tab.zoomed {
            return vec![(tab.focus.clone(), area)];
        }
        tab.root
            .layout(to_lrect(area))
            .into_iter()
            .map(|(p, r)| (p, to_rect(r)))
            .collect()
    }

    fn inner(r: Rect) -> Rect {
        Rect::new(r.x, r.y + 1, r.width, r.height.saturating_sub(1))
    }

    // ---------- requests ----------

    fn request(&self, what: &str, req: Request) {
        let (connector, tx, what) = (self.connector.clone(), self.tx.clone(), what.to_string());
        tokio::spawn(async move {
            let result = async {
                let mut c = connector.connect().await.map_err(|e| e.to_string())?;
                c.request(&req).await.map_err(|e| e.to_string())
            }
            .await;
            let _ = tx.send(Msg::Reply { what, result });
        });
    }

    fn ui(&self, what: &str, op: UiOp) {
        self.request(what, Request::Ui(op));
    }

    fn spawn_here(&self, argv: Vec<String>) -> Spawn {
        let area = Self::inner(self.main_area());
        Spawn {
            argv,
            cwd: None,
            env: client_env(&[]).ok(),
            rows: Some(area.height.max(2)),
            cols: Some(area.width.max(2)),
            name: None,
        }
    }

    // ---------- attach streams ----------

    /// Attach every visible pane (as controller, sized to its rectangle); keep recently used
    /// views attached so switching back is instant; drop the oldest beyond MAX_VIEWS.
    fn sync_views(&mut self) {
        let rects = self.pane_rects();
        for (pane, rect) in &rects {
            let inner = Self::inner(*rect);
            let size = (inner.height.max(1), inner.width.max(1));
            if !self.panes.contains_key(pane) {
                continue;
            }
            match self.views.get_mut(pane) {
                Some(v) => {
                    v.last_used = Instant::now();
                    if v.size != size && v.exited.is_none() {
                        v.size = size;
                        v.parser.set_size(
                            std::num::NonZeroU16::new(size.0).unwrap(),
                            std::num::NonZeroU16::new(size.1).unwrap(),
                        );
                        if v.role == Role::Observer {
                            let _ = v.tx.send(Request::Takeover {});
                        }
                        let _ = v.tx.send(Request::Resize {
                            rows: size.0,
                            cols: size.1,
                        });
                    }
                }
                None => self.open_view(pane, size),
            }
        }
        if self.views.len() > MAX_VIEWS {
            let visible: Vec<&String> = rects.iter().map(|(p, _)| p).collect();
            let mut old: Vec<(Instant, String)> = self
                .views
                .iter()
                .filter(|(p, _)| !visible.contains(p))
                .map(|(p, v)| (v.last_used, p.clone()))
                .collect();
            old.sort();
            for (_, p) in old.into_iter().take(self.views.len() - MAX_VIEWS) {
                self.views.remove(&p);
            }
        }
        // Views of panes that no longer exist.
        let panes = &self.panes;
        self.views.retain(|p, _| panes.contains_key(p));
    }

    fn open_view(&mut self, pane: &str, size: (u16, u16)) {
        let (req_tx, mut req_rx) = mpsc::unbounded_channel::<Request>();
        self.views.insert(
            pane.to_string(),
            PaneView {
                parser: vt100::Parser::new(
                    std::num::NonZeroU16::new(size.0.max(1)).unwrap(),
                    std::num::NonZeroU16::new(size.1.max(1)).unwrap(),
                    0,
                ),
                tx: req_tx,
                rev: 0,
                role: Role::Controller,
                size,
                exited: None,
                last_used: Instant::now(),
                alt: false,
            },
        );
        let (connector, tx, pane) = (self.connector.clone(), self.tx.clone(), pane.to_string());
        tokio::spawn(async move {
            let fail = |e: String| {
                let _ = tx.send(Msg::AttachFailed {
                    pane: pane.clone(),
                    error: e,
                });
            };
            let conn = match connector.connect().await {
                Ok(c) => c,
                Err(e) => return fail(e.to_string()),
            };
            let (mut r, mut w) = conn.into_parts();
            let req = Request::Attach(AttachPane {
                pane: pane.clone(),
                mode: AttachMode::Control,
                rows: size.0,
                cols: size.1,
            });
            if let Err(e) = w.send_body("a", serde_json::to_value(&req).unwrap()).await {
                return fail(e.to_string());
            }
            match r.next().await {
                Ok(Some(f)) => {
                    if let Err(e) = reply_result(f.body) {
                        return fail(e.to_string());
                    }
                }
                Ok(None) => return fail("closed".into()),
                Err(e) => return fail(e.to_string()),
            }
            loop {
                tokio::select! {
                    f = r.next() => match f {
                        Ok(Some(f)) => {
                            if let Ok(stream) = serde_json::from_value::<Stream>(f.body) {
                                let exit = matches!(stream, Stream::Exit { .. });
                                if tx.send(Msg::Frame { pane: pane.clone(), stream }).is_err() || exit {
                                    return;
                                }
                            }
                        }
                        // Closed without an Exit: report it, the view reconnects with a
                        // fresh snapshot on the next frame.
                        Ok(None) => return fail("stream closed".into()),
                        Err(e) => return fail(e.to_string()),
                    },
                    req = req_rx.recv() => match req {
                        Some(req) => {
                            if let Err(e) = w.send_body("a", serde_json::to_value(&req).unwrap()).await {
                                return fail(e.to_string());
                            }
                        }
                        None => return, // view dropped: detach
                    },
                }
            }
        });
    }

    fn send_input(&mut self, bytes: Vec<u8>) {
        // Typing returns to the live screen.
        self.scroll = None;
        if self.hold_input.is_some() {
            self.held.extend_from_slice(&bytes);
            return;
        }
        let Some(pane) = self.focused() else { return };
        if !self.views.contains_key(&pane) {
            // A tab/pane just selected whose view is still attaching: keep the keys for it.
            self.held.extend_from_slice(&bytes);
            self.hold_input = Some((Instant::now(), true));
            return;
        }
        if let Some(v) = self.views.get(&pane) {
            if v.role == Role::Observer {
                let _ = v.tx.send(Request::Takeover {});
            }
            let data_b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
            let _ = v.tx.send(Request::Input { data_b64 });
        }
    }

    /// The new pane exists (or the op failed): deliver what was typed meanwhile to the
    /// pane that is focused now.
    fn release_input(&mut self) {
        // The op replied; the keys go out as soon as the focused pane's view is attached
        // (see try_release_input, called after every view sync).
        if let Some((t, _)) = self.hold_input {
            self.hold_input = Some((t, true));
        }
        self.try_release_input();
    }

    /// Deliver held keys once the op replied and the focused pane has a view. After 3 s
    /// without that they are dropped (fail closed): they must not land in another pane.
    fn try_release_input(&mut self) {
        let Some((since, op_done)) = self.hold_input else {
            return;
        };
        let ready = self.focused().is_some_and(|p| self.views.contains_key(&p));
        if op_done && ready {
            self.hold_input = None;
            let held = std::mem::take(&mut self.held);
            if !held.is_empty() {
                self.send_input(held);
            }
        } else if since.elapsed() > Duration::from_secs(3) {
            self.hold_input = None;
            if !std::mem::take(&mut self.held).is_empty() {
                self.flash("keys typed while the pane was opening were dropped".to_string());
            }
        }
    }

    /// Focus / tab changes take effect locally at once, so keys typed right after them go to
    /// the new target; orchd's next session event confirms the same state.
    fn focus_local(&mut self, pane: &str) {
        let before = self.current_ws().map(|w| w.id.clone());
        if let Some((wi, ti)) = self.session.locate(pane) {
            let w = &mut self.session.workspaces[wi];
            w.active_tab = ti;
            w.tabs[ti].focus = pane.to_string();
            self.ws_id = Some(w.id.clone());
        }
        // Another workspace: raise it, so the phone's workspace bar knows what is on screen.
        let op = if self.current_ws().map(|w| w.id.clone()) != before {
            UiOp::Raise {
                pane: pane.to_string(),
            }
        } else {
            UiOp::Focus {
                pane: pane.to_string(),
            }
        };
        self.ui("focus", op);
    }

    /// Shows a workspace here and tells orchd (a raise), so `orch watch` reports it as shown
    /// and the phone's workspace bar follows.
    fn show_workspace(&mut self, id: String) {
        self.scroll = None;
        let changed = self.current_ws().map(|w| &w.id) != Some(&id);
        let pane = self.session.workspace(&id).and_then(|w| {
            w.tabs
                .get(w.active_tab.min(w.tabs.len().saturating_sub(1)))
                .map(|t| t.focus.clone())
        });
        self.ws_id = Some(id);
        if let (true, Some(pane)) = (changed, pane.filter(|p| !p.is_empty())) {
            self.ui("show", UiOp::Raise { pane });
        }
    }

    fn select_tab_local(&mut self, ws: &str, index: usize) {
        if let Some(w) = self.session.workspace_mut(ws) {
            if index < w.tabs.len() {
                w.active_tab = index;
            }
        }
        self.ui(
            "tab",
            UiOp::SelectTab {
                workspace: ws.to_string(),
                index,
            },
        );
    }

    /// Mirror the focused pane's input modes on the real terminal (arrow keys in vim/less,
    /// bracketed paste). Mouse reporting stays on for the TUI itself (see `mouse`).
    fn apply_outer_modes(&mut self) {
        let modes = self
            .focused()
            .and_then(|p| self.views.get(&p))
            .map(|v| {
                let s = v.parser.screen();
                format!(
                    "{}{}{}",
                    if s.application_cursor() {
                        "\x1b[?1h"
                    } else {
                        "\x1b[?1l"
                    },
                    if s.application_keypad() {
                        "\x1b="
                    } else {
                        "\x1b>"
                    },
                    if s.bracketed_paste() {
                        "\x1b[?2004h"
                    } else {
                        "\x1b[?2004l"
                    },
                )
            })
            .unwrap_or_default();
        if modes != self.outer_modes {
            let mut out = std::io::stdout();
            let _ = out.write_all(modes.as_bytes());
            let _ = out.flush();
            self.outer_modes = modes;
        }
    }

    // ---------- messages ----------

    fn handle(&mut self, m: Msg) -> Result<bool> {
        match m {
            Msg::Snapshot(s) => {
                self.tasks = s.tasks;
                self.session = s.session;
                self.panes = s.panes.into_iter().map(|p| (p.id.clone(), p)).collect();
                self.agents = s.agents;
                self.questions = s.questions;
                self.messages = s.messages.into_iter().collect();
                self.raise_seq = self.session.raised.as_ref().map_or(0, |r| r.seq);
                self.pick_start_workspace();
            }
            Msg::Event(e) => match *e {
                Event::Panes { panes } => {
                    self.panes = panes.into_iter().map(|p| (p.id.clone(), p)).collect();
                }
                Event::Session { session } => {
                    if session.version >= self.session.version {
                        self.session = session;
                    }
                    // Raised from the phone / `orch focus`: show that workspace.
                    if let Some(r) = self.session.raised.clone() {
                        if r.seq > self.raise_seq {
                            self.raise_seq = r.seq;
                            if self.session.workspace(&r.workspace).is_some() {
                                self.ws_id = Some(r.workspace);
                            }
                        }
                    }
                    if self
                        .ws_id
                        .as_deref()
                        .is_some_and(|id| self.session.workspace(id).is_none())
                    {
                        self.ws_id = self.session.workspaces.first().map(|w| w.id.clone());
                    }
                    if self.ws_id.is_none() {
                        self.ws_id = self.session.workspaces.first().map(|w| w.id.clone());
                    }
                }
                // Complete lists from the store: replace, never patch.
                Event::Tasks { tasks } => self.tasks = tasks,
                Event::Agents { agents } => self.agents = agents,
                Event::Questions { questions } => {
                    let new = questions
                        .iter()
                        .any(|q| !self.questions.iter().any(|o| o.id == q.id));
                    self.questions = questions;
                    if new {
                        self.flash(format!(
                            "⚑ an agent asks you something — {} a",
                            prefix_name(self.prefix)
                        ));
                    }
                }
                Event::Message { message } => {
                    if message.to == HUMAN && message.kind == "msg" {
                        self.flash(format!("💬 {}: {}", message.from, message.text));
                    }
                    self.messages.push_back(message);
                    while self.messages.len() > 500 {
                        self.messages.pop_front();
                    }
                }
            },
            Msg::EventsClosed(_) if self.restarting => {}
            Msg::EventsClosed(e) => return Err(anyhow!("lost orchd: {e}")),
            Msg::Restart => {
                self.restart = true;
                self.quit = true;
            }
            Msg::Frame { pane, stream } => {
                let Some(v) = self.views.get_mut(&pane) else {
                    return Ok(false);
                };
                match stream {
                    Stream::Screen {
                        base,
                        rev,
                        full,
                        data,
                        alt,
                        ..
                    } => {
                        if !full && base != v.rev {
                            let _ = v.tx.send(Request::Resnapshot {});
                        } else {
                            v.parser.process(data.as_bytes());
                            v.rev = rev;
                            v.alt = alt;
                        }
                    }
                    Stream::Role { role } => v.role = role,
                    Stream::Exit { code } => v.exited = Some(code),
                    _ => {}
                }
            }
            Msg::AttachFailed { pane, error } => {
                self.views.remove(&pane);
                self.flash(format!("{pane}: {error}"));
            }
            Msg::History { pane, text } => {
                if let Some(sc) = self.scroll.as_mut().filter(|s| s.pane == pane) {
                    match text {
                        Ok(t) => {
                            let mut lines: Vec<String> = t.lines().map(str::to_string).collect();
                            while lines.last().is_some_and(|l| l.trim().is_empty()) {
                                lines.pop();
                            }
                            sc.offset = sc.offset.min(lines.len().saturating_sub(1)).max(1);
                            sc.lines = Some(lines);
                        }
                        Err(e) => {
                            self.scroll = None;
                            self.flash(format!("history: {e}"));
                        }
                    }
                }
            }
            Msg::Keys(bytes) => return Ok(self.keys(bytes)),
            Msg::KeysFlush => return Ok(self.flush_pending_keys()),
            Msg::Reply { what, result } => {
                let creates = matches!(
                    what.as_str(),
                    "split" | "new tab" | "new agent" | "new workspace"
                );
                self.reply(&what, result);
                if creates {
                    self.release_input();
                }
            }
        }
        Ok(true)
    }

    fn reply(&mut self, what: &str, result: Result<Value, String>) {
        match result {
            Ok(v) => {
                if let Ok(s) = serde_json::from_value::<Session>(v["session"].clone()) {
                    if s.version >= self.session.version {
                        self.session = s;
                    }
                }
                // A new pane: follow it.
                if let Some(id) = v["pane"]["id"].as_str() {
                    if let Some((wi, _)) = self.session.locate(id) {
                        let ws = self.session.workspaces[wi].id.clone();
                        self.show_workspace(ws);
                    }
                }
                if what == "wake" {
                    if let Some(id) = self.wake_req.take() {
                        if self.session.workspace(&id).is_some() {
                            self.show_workspace(id);
                        }
                    }
                    self.flash("awake: agents resume");
                }
                if what == "sleep" && v["slept"] == true {
                    self.sleep_req = None;
                    self.flash(format!(
                        "asleep: {} (wake it from the w list)",
                        v["plan"]["label"].as_str().unwrap_or_default()
                    ));
                }
                if what == "answer" {
                    if v["won"] == false {
                        self.flash("already answered elsewhere");
                    } else {
                        self.flash("answered ✓");
                    }
                }
            }
            Err(e) => {
                if what == "restart" {
                    // orchd stays up: its going away is no longer expected.
                    self.restarting = false;
                }
                // Refused as busy: offer to force it, saying what would be interrupted.
                if what == "sleep" && e.contains("--force") {
                    if let Some(id) = self.sleep_req.take() {
                        let reason = e
                            .lines()
                            .skip(1)
                            .map(str::trim)
                            .collect::<Vec<_>>()
                            .join("\n");
                        self.mode = Mode::Prompt(
                            Prompt::ConfirmClose(Closing::Sleep(id, Some(reason))),
                            String::new(),
                        );
                        return;
                    }
                }
                self.flash(format!("{what}: {e}"))
            }
        }
    }

    fn pick_start_workspace(&mut self) {
        let cwd = std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.ws_id = self
            .session
            .workspaces
            .iter()
            .find(|w| w.cwd == cwd)
            .or_else(|| self.session.workspaces.first())
            .map(|w| w.id.clone());
        // What this TUI starts on is what is on screen now (for the phone's workspace bar).
        if let Some(pane) = self
            .current_tab()
            .map(|t| t.focus.clone())
            .filter(|p| !p.is_empty())
        {
            self.ui("show", UiOp::Raise { pane });
        }
        if self.session.workspaces.is_empty() && !self.session.sleeping.is_empty() {
            // Everything sleeps: offer the list (wake one there) instead of a new shell.
            self.mode = Mode::Workspaces(0);
        } else if self.session.workspaces.is_empty() && !self.started_ws {
            // First start: a workspace with a shell in this directory.
            self.started_ws = true;
            let mut spawn = self.spawn_here(Vec::new());
            spawn.cwd = Some(cwd);
            self.ui("new workspace", UiOp::NewWorkspace { label: None, spawn });
        }
    }

    // ---------- keys ----------

    /// Keys arrive in arbitrary chunks: an incomplete escape sequence, UTF-8 character or
    /// bracketed paste is kept until the rest arrives (a lone ESC becomes the Escape key after
    /// a short timeout).
    fn keys(&mut self, bytes: Vec<u8>) -> bool {
        let mut data = std::mem::take(&mut self.pending);
        data.extend_from_slice(&bytes);
        let mut i = 0;
        let mut tokens: Vec<Token> = Vec::new();
        while i < data.len() {
            match next_token(&data[i..]) {
                Some((t, n)) => {
                    tokens.push(t);
                    i += n;
                }
                None => {
                    self.pending = data[i..].to_vec();
                    if self.pending == [0x1b] {
                        let tx = self.tx.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(40)).await;
                            let _ = tx.send(Msg::KeysFlush);
                        });
                    }
                    break;
                }
            }
        }
        self.dispatch(tokens)
    }

    fn flush_pending_keys(&mut self) -> bool {
        if self.pending == [0x1b] {
            self.pending.clear();
            return self.dispatch(vec![Token::Key(vec![0x1b])]);
        }
        false
    }

    fn dispatch(&mut self, tokens: Vec<Token>) -> bool {
        let mut dirty = false;
        let mut forward: Vec<u8> = Vec::new();
        for t in tokens {
            if let Token::Mouse(m) = t {
                dirty = true;
                if !forward.is_empty() {
                    self.send_input(std::mem::take(&mut forward));
                }
                self.prefix_pending = false;
                self.mouse(m);
                continue;
            }
            match (t, &self.mode) {
                // A paste goes to the pane as-is (with its markers, which the pane asked for).
                (Token::Paste(raw, _), Mode::Normal) => {
                    dirty |= self.prefix_pending;
                    self.prefix_pending = false;
                    forward.extend_from_slice(&raw);
                }
                // In an overlay a paste is text for the input line — never a submit.
                (Token::Paste(_, text), _) => {
                    dirty = true;
                    self.overlay_paste(&text);
                }
                (Token::Key(key), Mode::Normal) if !self.prefix_pending => {
                    if key == [self.prefix] {
                        dirty = true;
                        self.prefix_pending = true;
                    } else {
                        forward.extend_from_slice(&key);
                    }
                }
                (Token::Key(key), Mode::Normal) => {
                    dirty = true;
                    self.prefix_pending = false;
                    if !forward.is_empty() {
                        self.send_input(std::mem::take(&mut forward));
                    }
                    if key == [self.prefix] {
                        forward.push(self.prefix);
                    } else {
                        self.command(&key);
                    }
                }
                (Token::Key(key), _) => {
                    dirty = true;
                    if !forward.is_empty() {
                        self.send_input(std::mem::take(&mut forward));
                    }
                    self.overlay_key(&key);
                }
                (Token::Mouse(_), _) => unreachable!(),
            }
        }
        if !forward.is_empty() {
            dirty |= self.scroll.is_some();
            dirty |= self.focused().is_some_and(|p| !self.views.contains_key(&p));
            self.send_input(forward);
        }
        dirty
    }

    // ---------- mouse (taps and the wheel from the phone or a desktop terminal) ----------

    fn mouse(&mut self, m: Mouse) {
        if !matches!(self.mode, Mode::Normal) {
            return self.overlay_mouse(m);
        }
        // A press went to a program: its drag and release go there too, wherever they happen
        // (coordinates are clamped to that pane).
        if let Some(p) = self.mouse_down.clone() {
            if !m.press || m.btn & 32 != 0 {
                match self.pane_rects().into_iter().find(|(q, _)| *q == p) {
                    Some((_, rect)) => self.forward_mouse(&p, rect, m),
                    None => self.mouse_down = None,
                }
                if !m.press {
                    self.mouse_down = None;
                }
                return;
            }
        }
        // Status bar: workspace list, tabs, needs-you, help.
        if m.y + 1 == self.size.1 {
            if m.left_press() {
                if let Some(hit) = self.status_hit(m.x) {
                    self.activate(hit);
                }
            }
            return;
        }
        if self.sidebar_shown() && m.x < SIDEBAR_W {
            if m.left_press() {
                let hit = self
                    .sidebar_lines(SIDEBAR_W)
                    .into_iter()
                    .nth(m.y as usize)
                    .and_then(|(_, h)| h);
                if let Some(hit) = hit {
                    self.activate(hit);
                }
            }
            return;
        }
        let Some((pane, rect)) = self
            .pane_rects()
            .into_iter()
            .find(|(_, r)| contains(*r, m.x, m.y))
        else {
            return;
        };
        if let Some(up) = m.wheel() {
            if m.press {
                self.wheel(&pane, rect, up, m);
            }
            return;
        }
        let scrolled = self.scroll.as_ref().is_some_and(|s| s.pane == pane);
        let focused = self.focused().as_deref() == Some(pane.as_str());
        if m.left_press() && (m.y == rect.y || scrolled || !focused) {
            // A tap on the title bar, a scrolled-back pane or another pane: back to live, focus.
            if scrolled {
                self.scroll = None;
            }
            if !focused {
                self.focus_local(&pane);
            }
            return;
        }
        if m.y == rect.y || scrolled {
            return;
        }
        if focused || self.mouse_down.as_deref() == Some(pane.as_str()) {
            self.forward_mouse(&pane, rect, m);
        }
    }

    fn activate(&mut self, hit: Hit) {
        match hit {
            Hit::Workspaces => {
                let cur = self
                    .ws_id
                    .as_ref()
                    .and_then(|id| self.session.workspaces.iter().position(|w| &w.id == id))
                    .unwrap_or(0);
                self.mode = Mode::Workspaces(cur);
            }
            Hit::Workspace(i) => {
                if let Some(id) = self.session.workspaces.get(i).map(|w| w.id.clone()) {
                    self.show_workspace(id);
                }
            }
            Hit::Tab(i) => {
                if let Some(ws) = self.current_ws().map(|w| w.id.clone()) {
                    self.scroll = None;
                    self.select_tab_local(&ws, i);
                }
            }
            Hit::Pane(p) => {
                self.scroll = None;
                self.focus_local(&p);
            }
            Hit::NeedsYou => self.mode = Mode::NeedsYou(0),
            Hit::Help => {
                self.help_scroll = 0;
                self.mode = Mode::Help;
            }
            Hit::NewTab => self.new_tab(),
        }
    }

    /// The wheel over a pane: programs that track the mouse get it; full-screen programs
    /// (less, vim without mouse) get arrow keys; a shell scrolls back through its history.
    fn wheel(&mut self, pane: &str, rect: Rect, up: bool, m: Mouse) {
        if let Some(sc) = self.scroll.as_mut().filter(|s| s.pane == pane) {
            if up {
                let h = Self::inner(rect).height as usize;
                let max = sc
                    .lines
                    .as_ref()
                    .map_or(usize::MAX, |l| l.len().saturating_sub(h).max(1));
                sc.offset = (sc.offset + WHEEL_LINES).min(max);
            } else {
                sc.offset = sc.offset.saturating_sub(WHEEL_LINES);
                if sc.offset == 0 {
                    self.scroll = None;
                }
            }
            return;
        }
        let Some(v) = self.views.get(pane) else {
            return;
        };
        let s = v.parser.screen();
        if s.mouse_protocol_mode() != vt100::MouseProtocolMode::None {
            self.forward_mouse(pane, rect, m);
        } else if v.alt {
            let key: &[u8] = match (s.application_cursor(), up) {
                (true, true) => b"\x1bOA",
                (true, false) => b"\x1bOB",
                (false, true) => b"\x1b[A",
                (false, false) => b"\x1b[B",
            };
            self.send_to(pane, key.repeat(WHEEL_LINES));
        } else if up {
            self.scroll = Some(Scroll {
                pane: pane.to_string(),
                lines: None,
                offset: WHEEL_LINES,
            });
            self.fetch_history(pane);
        }
    }

    /// A mouse event for a program in a pane that asked for mouse reports, in its own
    /// coordinates and encoding.
    fn forward_mouse(&mut self, pane: &str, rect: Rect, m: Mouse) {
        let inner = Self::inner(rect);
        let Some(v) = self.views.get(pane) else {
            return;
        };
        let s = v.parser.screen();
        let mode = s.mouse_protocol_mode();
        let release = !m.press;
        let wheel = m.wheel().is_some();
        let wanted = match mode {
            vt100::MouseProtocolMode::None => false,
            vt100::MouseProtocolMode::Press => m.press && !wheel,
            _ => true,
        };
        if !wanted {
            return;
        }
        let cx =
            m.x.saturating_sub(inner.x)
                .min(inner.width.saturating_sub(1)) as u32
                + 1;
        let cy =
            m.y.saturating_sub(inner.y)
                .min(inner.height.saturating_sub(1)) as u32
                + 1;
        let bytes = match s.mouse_protocol_encoding() {
            vt100::MouseProtocolEncoding::Sgr => format!(
                "\x1b[<{};{cx};{cy}{}",
                m.btn,
                if release { 'm' } else { 'M' }
            )
            .into_bytes(),
            enc => {
                // X10-style: a release has no button (3), each value offset by 32.
                let b = if release {
                    3 | (m.btn & (4 | 8 | 16))
                } else {
                    m.btn
                } as u32;
                let mut out = b"\x1b[M".to_vec();
                for val in [b + 32, cx + 32, cy + 32] {
                    if enc == vt100::MouseProtocolEncoding::Utf8 {
                        let mut buf = [0u8; 4];
                        let Some(c) = char::from_u32(val) else { return };
                        out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                    } else if val > 255 {
                        return; // beyond what the encoding can say
                    } else {
                        out.push(val as u8);
                    }
                }
                out
            }
        };
        if m.press && !wheel {
            self.mouse_down = Some(pane.to_string());
        } else if release {
            self.mouse_down = None;
        }
        self.send_to(pane, bytes);
    }

    /// Input for a pane that may not be the focused one (the wheel over another pane).
    fn send_to(&mut self, pane: &str, bytes: Vec<u8>) {
        if self.focused().as_deref() == Some(pane) {
            return self.send_input(bytes);
        }
        if let Some(v) = self.views.get(pane) {
            if v.role == Role::Observer {
                let _ = v.tx.send(Request::Takeover {});
            }
            let data_b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
            let _ = v.tx.send(Request::Input { data_b64 });
        }
    }

    fn fetch_history(&self, pane: &str) {
        let (connector, tx, pane) = (self.connector.clone(), self.tx.clone(), pane.to_string());
        tokio::spawn(async move {
            let req = Request::Read(ReadPane {
                pane: pane.clone(),
                lines: Some(3000),
                source: ReadSource::Recent,
            });
            let text = async {
                let mut c = connector.connect().await.map_err(|e| e.to_string())?;
                let v = c.request(&req).await.map_err(|e| e.to_string())?;
                v["text"]
                    .as_str()
                    .map(str::to_string)
                    .ok_or_else(|| "no text in reply".to_string())
            }
            .await;
            let _ = tx.send(Msg::History { pane, text });
        });
    }

    fn overlay_mouse(&mut self, m: Mouse) {
        if let Some(up) = m.wheel() {
            if m.press
                && matches!(
                    self.mode,
                    Mode::Workspaces(_) | Mode::NeedsYou(_) | Mode::Help
                )
            {
                self.overlay_key(if up { b"\x1b[A" } else { b"\x1b[B" });
            }
            return;
        }
        if !m.left_press() {
            return;
        }
        let (outer, inner) = match &self.mode {
            Mode::Help | Mode::Normal => {
                self.mode = Mode::Normal;
                return;
            }
            Mode::Workspaces(_) => self.workspaces_popup(),
            Mode::NeedsYou(_) => self.needs_you_popup(),
            Mode::Comms(_) => self.comms_popup(),
            Mode::Prompt(p, _) => self.prompt_popup(p),
        };
        if !contains(outer, m.x, m.y) {
            // A tap outside a popup closes it.
            self.mode = Mode::Normal;
            return;
        }
        if !contains(inner, m.x, m.y) {
            return;
        }
        let row = (m.y - inner.y) as usize;
        if let Mode::Prompt(Prompt::ConfirmClose(c), _) = &self.mode {
            // The buttons on the last row.
            if m.y + 1 == inner.y + inner.height {
                let x = (m.x - inner.x) as usize;
                let yes = CLOSE_YES.chars().count();
                let no_at = yes + 3;
                if x < yes {
                    let c = c.clone();
                    self.mode = Mode::Normal;
                    self.close(c);
                } else if x >= no_at && x < no_at + CLOSE_NO.chars().count() {
                    self.mode = Mode::Normal;
                }
            }
            return;
        }
        match self.mode {
            Mode::Workspaces(cur) => {
                // Workspaces, the sleeping ones, a blank row, then the action rows (scrolled to
                // keep `cur` shown).
                let n = self.session.workspaces.len() + self.session.sleeping.len();
                let row = row + self.workspaces_offset(cur);
                let sel = match row {
                    r if r < n => Some(r),
                    r if r > n && r <= n + self.ws_actions().len() => Some(r - 1),
                    _ => None,
                };
                if let Some(sel) = sel {
                    self.mode = Mode::Workspaces(sel);
                    self.overlay_key(b"\r");
                }
            }
            Mode::NeedsYou(_) if row < self.needs_you().len() => {
                self.mode = Mode::NeedsYou(row);
                self.overlay_key(b"\r");
            }
            _ => {}
        }
    }

    fn overlay_paste(&mut self, text: &str) {
        let flat = text.replace(['\r', '\n'], " ");
        match &mut self.mode {
            Mode::Comms(input) | Mode::Prompt(_, input) => input.push_str(&flat),
            _ => {}
        }
    }

    fn command(&mut self, key: &[u8]) {
        let focused = self.focused();
        let ws = self
            .current_ws()
            .map(|w| (w.id.clone(), w.active_tab, w.tabs.len()));
        let toward = match key {
            b"h" | b"\x1b[D" => Some(Toward::Left),
            b"l" | b"\x1b[C" => Some(Toward::Right),
            b"k" | b"\x1b[A" => Some(Toward::Up),
            b"j" | b"\x1b[B" => Some(Toward::Down),
            _ => None,
        };
        if let Some(t) = toward {
            let rects: Vec<(String, LRect)> = self
                .pane_rects()
                .into_iter()
                .map(|(p, r)| (p, to_lrect(r)))
                .collect();
            if let Some(n) = focused.as_deref().and_then(|f| neighbor(&rects, f, t)) {
                self.focus_local(&n);
            }
            return;
        }
        match key {
            b"c" => self.new_tab(),
            b"&" => {
                if let Some(w) = self.current_ws() {
                    self.mode = Mode::Prompt(
                        Prompt::ConfirmClose(Closing::Tab(
                            w.id.clone(),
                            w.tabs
                                .get(w.active_tab)
                                .map(|t| t.id.clone())
                                .unwrap_or_default(),
                        )),
                        String::new(),
                    );
                }
            }
            b"v" | b"%" => self.split(Dir::Right, Vec::new()),
            b"s" | b"\"" => self.split(Dir::Down, Vec::new()),
            b"x" => {
                if let Some(p) = focused {
                    self.mode = Mode::Prompt(Prompt::ConfirmClose(Closing::Pane(p)), String::new());
                }
            }
            b"z" => {
                if let Some(p) = focused {
                    self.ui("zoom", UiOp::ToggleZoom { pane: p });
                }
            }
            b"H" | b"L" | b"K" | b"J" => {
                if let Some(p) = focused {
                    let (dir, delta) = match key {
                        b"H" => (Dir::Right, -0.05),
                        b"L" => (Dir::Right, 0.05),
                        b"K" => (Dir::Down, -0.05),
                        _ => (Dir::Down, 0.05),
                    };
                    self.ui(
                        "resize",
                        UiOp::Resize {
                            pane: p,
                            dir,
                            delta,
                        },
                    );
                }
            }
            b"n" | b"p" => {
                if let Some((ws, active, n)) = ws {
                    if n > 1 {
                        let index = if key == b"n" {
                            (active + 1) % n
                        } else {
                            (active + n - 1) % n
                        };
                        self.select_tab_local(&ws, index);
                    }
                }
            }
            [d @ b'1'..=b'9'] => {
                if let Some((ws, _, _)) = ws {
                    let index = (d - b'1') as usize;
                    self.select_tab_local(&ws, index);
                }
            }
            b"(" | b")" => {
                let n = self.session.workspaces.len();
                if n > 1 {
                    let cur = self
                        .session
                        .workspaces
                        .iter()
                        .position(|w| Some(&w.id) == self.ws_id.as_ref())
                        .unwrap_or(0);
                    let next = if key == b")" {
                        (cur + 1) % n
                    } else {
                        (cur + n - 1) % n
                    };
                    let id = self.session.workspaces[next].id.clone();
                    self.show_workspace(id);
                }
            }
            b"w" => {
                let cur = self
                    .session
                    .workspaces
                    .iter()
                    .position(|w| Some(&w.id) == self.ws_id.as_ref())
                    .unwrap_or(0);
                self.mode = Mode::Workspaces(cur);
            }
            b"S" => {
                if let Some(id) = self.current_ws().map(|w| w.id.clone()) {
                    self.mode = Mode::Prompt(
                        Prompt::ConfirmClose(Closing::Sleep(id, None)),
                        String::new(),
                    );
                }
            }
            b"N" => {
                self.mode = Mode::Prompt(
                    Prompt::NewWorkspace,
                    self.current_ws().map(|w| w.cwd.clone()).unwrap_or_default(),
                )
            }
            b"A" => self.mode = Mode::Prompt(Prompt::NewAgent, "claude".into()),
            b"," => self.mode = Mode::Prompt(Prompt::RenameTab, String::new()),
            b"$" => {
                self.mode = Mode::Prompt(
                    Prompt::RenameWorkspace,
                    self.current_ws()
                        .map(|w| w.label.clone())
                        .unwrap_or_default(),
                )
            }
            b"b" => self.toggle_sidebar(),
            b"a" => self.mode = Mode::NeedsYou(0),
            b"m" => self.mode = Mode::Comms(String::new()),
            b"t" => {
                if let Some(v) = focused.as_ref().and_then(|p| self.views.get(p)) {
                    let _ = v.tx.send(Request::Takeover {});
                }
            }
            b"d" | b"q" => self.quit = true,
            b"?" => {
                self.help_scroll = 0;
                self.mode = Mode::Help;
            }
            _ => {}
        }
    }

    fn split(&mut self, dir: Dir, argv: Vec<String>) {
        if let Some(p) = self.focused() {
            self.hold_input = Some((Instant::now(), false));
            let spawn = self.spawn_here(argv);
            self.ui(
                "split",
                UiOp::Split {
                    pane: p,
                    dir,
                    spawn,
                },
            );
        }
    }

    fn needs_you(&self) -> Vec<(String, Option<i64>, Option<String>)> {
        // (label, question id, pane to jump to)
        let mut out: Vec<(String, Option<i64>, Option<String>)> = self
            .questions
            .iter()
            .map(|q| {
                let opts = if q.options.is_empty() {
                    String::new()
                } else {
                    format!(
                        "  [{}]",
                        q.options
                            .iter()
                            .enumerate()
                            .map(|(i, o)| format!("{} {o}", i + 1))
                            .collect::<Vec<_>>()
                            .join(" · ")
                    )
                };
                (
                    format!("❓ #{} {}: {}{opts}", q.id, q.from, q.text),
                    Some(q.id),
                    None,
                )
            })
            .collect();
        let mut blocked: Vec<&PaneInfo> = self
            .panes
            .values()
            .filter(|p| p.agent_status.as_deref() == Some("blocked"))
            .collect();
        blocked.sort_by(|a, b| a.id.cmp(&b.id));
        for p in blocked {
            let ws = self
                .session
                .locate(&p.id)
                .map(|(wi, _)| self.session.workspaces[wi].label.clone())
                .unwrap_or_default();
            out.push((
                format!(
                    "⚠ {} ({}, {ws}) waits for a decision on screen",
                    p.id,
                    p.agent.clone().unwrap_or_default()
                ),
                None,
                Some(p.id.clone()),
            ));
        }
        out
    }

    fn overlay_key(&mut self, key: &[u8]) {
        let esc = key == b"\x1b";
        let enter = key == b"\r" || key == b"\n";
        let up = key == b"\x1b[A" || key == b"k";
        let down = key == b"\x1b[B" || key == b"j";
        let mode = std::mem::replace(&mut self.mode, Mode::Normal);
        self.mode = match mode {
            Mode::Help => {
                if up || down {
                    let max = self.help_max_scroll();
                    self.help_scroll = if up {
                        self.help_scroll.saturating_sub(1)
                    } else {
                        self.help_scroll.saturating_add(1)
                    }
                    .min(max);
                    Mode::Help
                } else {
                    Mode::Normal
                }
            }
            Mode::Workspaces(sel) => {
                let n = self.session.workspaces.len() + self.session.sleeping.len();
                if esc {
                    Mode::Normal
                } else if enter {
                    self.workspace_row(sel)
                } else if up {
                    Mode::Workspaces(sel.saturating_sub(1))
                } else if down {
                    Mode::Workspaces((sel + 1).min(n + self.ws_actions().len() - 1))
                } else if let [d @ b'1'..=b'9'] = key {
                    if let Some(id) = self
                        .session
                        .workspaces
                        .get((d - b'1') as usize)
                        .map(|w| w.id.clone())
                    {
                        self.show_workspace(id);
                    }
                    Mode::Normal
                } else {
                    Mode::Workspaces(sel)
                }
            }
            Mode::NeedsYou(sel) => {
                let items = self.needs_you();
                if esc {
                    Mode::Normal
                } else if up {
                    Mode::NeedsYou(sel.saturating_sub(1))
                } else if down {
                    Mode::NeedsYou((sel + 1).min(items.len().saturating_sub(1)))
                } else if enter {
                    match items.get(sel) {
                        Some((_, Some(q), _)) => Mode::Prompt(Prompt::Answer(*q), String::new()),
                        Some((_, None, Some(pane))) => {
                            let pane = pane.clone();
                            self.focus_local(&pane);
                            Mode::Normal
                        }
                        _ => Mode::Normal,
                    }
                } else {
                    Mode::NeedsYou(sel)
                }
            }
            Mode::Comms(mut input) => {
                if esc {
                    Mode::Normal
                } else if enter {
                    let text = input.trim().to_string();
                    if let Some(rest) = text.strip_prefix('@') {
                        if let Some((to, body)) = rest.split_once(' ') {
                            self.request(
                                "message",
                                Request::SendMessage(SendMessage {
                                    from: HUMAN.into(),
                                    to: to.into(),
                                    text: body.trim().into(),
                                    thread: None,
                                    wake: false,
                                }),
                            );
                            Mode::Comms(String::new())
                        } else {
                            self.flash("write: @agent message");
                            Mode::Comms(input)
                        }
                    } else {
                        if !text.is_empty() {
                            self.flash("start with @agent-name (or @all)");
                        }
                        Mode::Comms(input)
                    }
                } else {
                    edit_line(&mut input, key);
                    Mode::Comms(input)
                }
            }
            Mode::Prompt(p, mut input) => {
                if esc {
                    Mode::Normal
                } else if let Prompt::ConfirmClose(c) = &p {
                    if key == b"y" || key == b"Y" || enter {
                        self.close(c.clone());
                    }
                    Mode::Normal
                } else if enter {
                    self.submit_prompt(p, input.trim().to_string());
                    Mode::Normal
                } else {
                    edit_line(&mut input, key);
                    Mode::Prompt(p, input)
                }
            }
            Mode::Normal => Mode::Normal,
        };
    }

    fn submit_prompt(&mut self, p: Prompt, input: String) {
        let ws = self.current_ws().map(|w| (w.id.clone(), w.active_tab));
        match p {
            Prompt::NewWorkspace => {
                let cwd = if input.is_empty() {
                    None
                } else {
                    Some(expand_home(&input))
                };
                let mut spawn = self.spawn_here(Vec::new());
                spawn.cwd = cwd;
                self.ui("new workspace", UiOp::NewWorkspace { label: None, spawn });
            }
            Prompt::NewAgent => {
                if let Some((ws, _)) = ws {
                    let argv: Vec<String> = input.split_whitespace().map(str::to_string).collect();
                    if argv.is_empty() {
                        return;
                    }
                    let spawn = self.spawn_here(argv);
                    self.hold_input = Some((Instant::now(), false));
                    self.ui(
                        "new agent",
                        UiOp::NewTab {
                            workspace: ws,
                            spawn,
                        },
                    );
                }
            }
            Prompt::RenameTab => {
                if let (Some((ws, index)), false) = (ws, input.is_empty()) {
                    self.ui(
                        "rename",
                        UiOp::RenameTab {
                            tab: self
                                .session
                                .workspace(&ws)
                                .and_then(|w| w.tabs.get(index))
                                .map(|t| t.id.clone()),
                            workspace: ws,
                            index,
                            label: input,
                        },
                    );
                }
            }
            Prompt::RenameWorkspace => {
                if let (Some((ws, _)), false) = (ws, input.is_empty()) {
                    self.ui(
                        "rename",
                        UiOp::RenameWorkspace {
                            workspace: ws,
                            label: input,
                        },
                    );
                }
            }
            Prompt::Answer(id) => {
                if input.is_empty() {
                    return;
                }
                let mut answer = input.clone();
                if let Ok(n) = input.parse::<usize>() {
                    if let Some(o) = self
                        .questions
                        .iter()
                        .find(|q| q.id == id)
                        .and_then(|q| q.options.get(n.wrapping_sub(1)))
                    {
                        answer = o.clone();
                    }
                }
                self.request(
                    "answer",
                    Request::Answer {
                        id,
                        answer,
                        by: "tui".into(),
                    },
                );
            }
            Prompt::ConfirmClose(_) => {}
        }
    }

    // ---------- drawing ----------

    fn draw(&self, f: &mut ratatui::Frame) {
        let full = f.area();
        let main = self.main_area();
        // Gaps between panes show as a dim separator background.
        f.render_widget(
            Block::default().style(Style::default().bg(Color::Indexed(236))),
            main,
        );
        let focused = self.focused();
        let mut cursor = None;
        if let Some(tab) = self.current_tab().filter(|t| !t.zoomed) {
            for border in tab.root.vertical_borders(to_lrect(main)) {
                let rect = to_rect(border);
                f.render_widget(
                    Paragraph::new(vec![Line::from("│"); rect.height as usize])
                        .style(Style::default().fg(Color::DarkGray)),
                    rect,
                );
            }
        }
        for (pane, rect) in self.pane_rects() {
            let is_focus = focused.as_deref() == Some(pane.as_str());
            let info = self.panes.get(&pane);
            let (mark, color) = status_mark(shown_status(info));
            let mark = format!("{mark}{}", background_suffix(info));
            let name = info
                .and_then(|i| i.name.clone())
                .or_else(|| info.and_then(|i| i.agent.clone()))
                .unwrap_or_else(|| info.map(|i| i.argv.join(" ")).unwrap_or_default());
            let title_text = info.map(|i| i.title.clone()).unwrap_or_default();
            let exited = info
                .and_then(|i| i.exit_code.map(|c| format!(" exited {c}")))
                .unwrap_or_default();
            let bar_style = if is_focus {
                Style::default()
                    .bg(Color::Blue)
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().bg(Color::Indexed(238)).fg(Color::Gray)
            };
            let title = Line::from(vec![
                Span::styled(format!(" {mark} "), bar_style.fg(color)),
                Span::styled(format!("{pane} {name}{exited} "), bar_style),
                Span::styled(
                    if title_text.is_empty() {
                        String::new()
                    } else {
                        format!("· {title_text}")
                    },
                    bar_style.remove_modifier(Modifier::BOLD),
                ),
            ]);
            f.render_widget(
                Paragraph::new(title).style(bar_style),
                Rect::new(rect.x, rect.y, rect.width, 1.min(rect.height)),
            );
            let inner = Self::inner(rect);
            f.render_widget(Clear, inner);
            if let Some(sc) = self.scroll.as_ref().filter(|s| s.pane == pane) {
                self.draw_scroll(f, sc, rect);
                continue;
            }
            match self.views.get(&pane) {
                Some(v) => {
                    f.render_widget(ScreenWidget(v.parser.screen()), inner);
                    let s = v.parser.screen();
                    if is_focus && !s.hide_cursor() {
                        let (r, c) = s.cursor_position();
                        if r < inner.height && c < inner.width {
                            cursor = Some((inner.x + c, inner.y + r));
                        }
                    }
                }
                None => f.render_widget(Paragraph::new(" connecting…"), inner),
            }
        }
        if self.current_tab().is_none() {
            f.render_widget(
                Paragraph::new(format!(
                    "\n  No workspace yet.  {} N = new workspace, {} ? = help",
                    prefix_name(self.prefix),
                    prefix_name(self.prefix)
                )),
                main,
            );
        }
        if self.sidebar_shown() {
            self.draw_sidebar(
                f,
                Rect::new(
                    0,
                    0,
                    SIDEBAR_W.min(full.width),
                    full.height.saturating_sub(1),
                ),
            );
        }
        self.draw_status(
            f,
            Rect::new(0, full.height.saturating_sub(1), full.width, 1),
        );
        match &self.mode {
            Mode::Normal => {
                if let Some((x, y)) = cursor {
                    f.set_cursor_position((x, y));
                }
            }
            Mode::Help => self.draw_help(f),
            Mode::Workspaces(sel) => self.draw_workspaces(f, *sel),
            Mode::NeedsYou(sel) => self.draw_needs_you(f, *sel),
            Mode::Comms(input) => self.draw_comms(f, input),
            Mode::Prompt(p, input) => self.draw_prompt(f, p, input),
        }
    }

    /// A pane scrolled back: its history, with a bar saying how far up it is.
    fn draw_scroll(&self, f: &mut ratatui::Frame, sc: &Scroll, rect: Rect) {
        let inner = Self::inner(rect);
        let h = inner.height as usize;
        let text: Vec<Line> = match &sc.lines {
            None => vec![Line::from(" loading history…")],
            Some(lines) => {
                let end = lines.len().saturating_sub(sc.offset);
                let start = end.saturating_sub(h);
                lines[start..end]
                    .iter()
                    .map(|l| Line::from(l.clone()))
                    .collect()
            }
        };
        f.render_widget(Paragraph::new(text), inner);
        let bar = format!(" ↑ {} lines up — scroll down or tap to return ", sc.offset);
        f.render_widget(
            Paragraph::new(bar).style(Style::default().bg(Color::Yellow).fg(Color::Black)),
            Rect::new(rect.x, rect.y, rect.width, 1.min(rect.height)),
        );
    }

    fn ws_status(&self, w: &orch_proto::layout::Workspace) -> Option<&'static str> {
        let mut best: Option<&'static str> = None;
        for t in &w.tabs {
            for p in t.root.panes() {
                match shown_status(self.panes.get(&p)) {
                    Some("blocked") => return Some("blocked"),
                    Some("working") => best = Some("working"),
                    Some(BACKGROUND) if best != Some("working") => best = Some(BACKGROUND),
                    Some("idle") if best.is_none() => best = Some("idle"),
                    _ => {}
                }
            }
        }
        best
    }

    /// Sidebar rows (row 0 at the top), each with what tapping it does.
    fn sidebar_lines(&self, width: u16) -> Vec<(Line<'static>, Option<Hit>)> {
        let now = std::time::UNIX_EPOCH
            .elapsed()
            .map_or(0, |d| d.as_millis() as i64);
        self.sidebar_lines_at(width, now)
    }

    fn sidebar_lines_at(&self, width: u16, now_ms: i64) -> Vec<(Line<'static>, Option<Hit>)> {
        let mut lines: Vec<(Line<'static>, Option<Hit>)> = vec![(
            Line::from(Span::styled(
                " WORKSPACES",
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD),
            )),
            None,
        )];
        for (i, w) in self.session.workspaces.iter().enumerate() {
            let cur = Some(&w.id) == self.ws_id.as_ref() || (self.ws_id.is_none() && i == 0);
            let (mark, color) = status_mark(self.ws_status(w));
            let style = if cur {
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Gray)
            };
            lines.push((
                Line::from(vec![
                    Span::styled(format!(" {mark}"), Style::default().fg(color)),
                    Span::styled(format!(" {} {}", i + 1, w.label), style),
                    Span::styled(
                        format!(
                            " {}",
                            if w.tabs.len() > 1 {
                                format!("·{}", w.tabs.len())
                            } else {
                                String::new()
                            }
                        ),
                        Style::default().fg(Color::DarkGray),
                    ),
                ]),
                Some(Hit::Workspace(i)),
            ));
        }
        lines.push((Line::from(""), None));
        lines.push((
            Line::from(Span::styled(
                " AGENTS",
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD),
            )),
            None,
        ));
        // Agents on screen (pane detection) + agents on the bus.
        let mut shown: Vec<String> = Vec::new();
        let mut panes: Vec<&PaneInfo> = self.panes.values().filter(|p| p.agent.is_some()).collect();
        panes.sort_by(|a, b| a.id.cmp(&b.id));
        for p in panes {
            let bus = self
                .agents
                .iter()
                .find(|a| a.pane.as_deref() == Some(&format!("orch:{}", p.id)));
            let name = bus
                .map(|a| a.name.clone())
                .unwrap_or_else(|| format!("{} {}", p.id, p.agent.clone().unwrap_or_default()));
            if let Some(b) = bus {
                shown.push(b.name.clone());
            }
            let (mark, color) = status_mark(shown_status(Some(p)));
            let bg = background_suffix(Some(p));
            lines.push((
                Line::from(vec![
                    Span::styled(format!(" {mark} "), Style::default().fg(color)),
                    Span::raw(truncate(
                        &name,
                        (width as usize).saturating_sub(4 + bg.chars().count()),
                    )),
                    Span::styled(bg, Style::default().fg(color)),
                ]),
                Some(Hit::Pane(p.id.clone())),
            ));
        }
        for a in &self.agents {
            if shown.contains(&a.name) || a.pane.as_deref().is_some_and(|p| p.starts_with("orch:"))
            {
                continue;
            }
            if now_ms - a.last_seen_ms > STALE_MS {
                continue;
            }
            let (mark, color) = status_mark(Some(a.status.as_str()));
            lines.push((
                Line::from(vec![
                    Span::styled(format!(" {mark} "), Style::default().fg(color)),
                    Span::styled(
                        truncate(&a.name, (width as usize).saturating_sub(4)),
                        Style::default().fg(Color::Gray),
                    ),
                ]),
                None,
            ));
        }
        let open = self.needs_you().len();
        if open > 0 {
            lines.push((Line::from(""), None));
            lines.push((
                Line::from(Span::styled(
                    format!(" ⚑ {open} need you  ({} a)", prefix_name(self.prefix)),
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                )),
                Some(Hit::NeedsYou),
            ));
        }
        lines
    }

    fn draw_sidebar(&self, f: &mut ratatui::Frame, area: Rect) {
        let lines: Vec<Line> = self
            .sidebar_lines(area.width)
            .into_iter()
            .map(|(l, _)| l)
            .collect();
        f.render_widget(
            Paragraph::new(lines).block(
                Block::default()
                    .borders(Borders::RIGHT)
                    .border_style(Style::default().fg(Color::DarkGray)),
            ),
            area,
        );
    }

    fn sidebar_shown(&self) -> bool {
        self.sidebar && self.size.0 >= 60
    }

    /// The status bar as spans, each with what tapping it does.
    fn status_spans(&self, width: u16) -> Vec<(Span<'static>, Option<Hit>)> {
        let mut spans: Vec<(Span<'static>, Option<Hit>)> = Vec::new();
        let base = Style::default().bg(Color::Indexed(235)).fg(Color::Gray);
        if self.prefix_pending {
            spans.push((
                Span::styled(
                    " PREFIX ",
                    Style::default().bg(Color::Yellow).fg(Color::Black),
                ),
                None,
            ));
        }
        if let Some(w) = self.current_ws() {
            // Without the sidebar (phone) the workspace name opens the workspace list.
            let menu = if self.sidebar_shown() { "" } else { "☰ " };
            spans.push((
                Span::styled(
                    format!(" {menu}{} ", w.label),
                    base.fg(Color::White).add_modifier(Modifier::BOLD),
                ),
                Some(Hit::Workspaces),
            ));
            for (i, t) in w.tabs.iter().enumerate() {
                let style = if i == w.active_tab {
                    base.bg(Color::Blue).fg(Color::White)
                } else {
                    base
                };
                let label = if t.label == (i + 1).to_string() {
                    t.label.clone()
                } else {
                    format!("{}:{}", i + 1, t.label)
                };
                let zoom = if t.zoomed { "+" } else { "" };
                spans.push((
                    Span::styled(format!(" {label}{zoom} "), style),
                    Some(Hit::Tab(i)),
                ));
            }
            spans.push((Span::styled(" + ", base.fg(Color::Cyan)), Some(Hit::NewTab)));
        }
        if let Some((msg, _)) = &self.status {
            spans.push((
                Span::styled(format!("  {msg}"), base.fg(Color::Yellow)),
                None,
            ));
        }
        let open = self.needs_you().len();
        let working = self
            .panes
            .values()
            .filter(|p| p.agent_status.as_deref() == Some("working"))
            .count();
        let idle = self
            .panes
            .values()
            .filter(|p| shown_status(Some(p)) == Some("idle"))
            .count();
        let background = self
            .panes
            .values()
            .filter(|p| shown_status(Some(p)) == Some(BACKGROUND))
            .count();
        let background = if background > 0 {
            format!("◐ {background}  ")
        } else {
            String::new()
        };
        let clock = {
            let t = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let mut tm: libc::tm = unsafe { std::mem::zeroed() };
            unsafe { libc::localtime_r(&(t as libc::time_t), &mut tm) };
            format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
        };
        let mut right: Vec<(Span<'static>, Option<Hit>)> = Vec::new();
        if open > 0 {
            right.push((
                Span::styled(format!("⚑ {open}  "), base.fg(Color::Red)),
                Some(Hit::NeedsYou),
            ));
        }
        right.push((
            Span::styled(
                format!("● {working}  {background}○ {idle}  {clock}  "),
                base,
            ),
            None,
        ));
        right.push((
            Span::styled(format!("{} ? help ", prefix_name(self.prefix)), base),
            Some(Hit::Help),
        ));
        // Narrow (phone): the clock and counts go first, then help; "⚑ n" never goes — it
        // moves next to the workspace name if even that doesn't fit.
        let w =
            |v: &[(Span<'static>, Option<Hit>)]| v.iter().map(|(s, _)| s.width()).sum::<usize>();
        if w(&spans) + w(&right) > width as usize {
            right.retain(|(_, h)| h.is_some());
        }
        if w(&spans) + w(&right) > width as usize {
            right.retain(|(_, h)| *h != Some(Hit::Help));
        }
        if w(&spans) + w(&right) > width as usize && !right.is_empty() {
            let at = spans
                .iter()
                .position(|(_, h)| *h == Some(Hit::Workspaces))
                .map_or(0, |i| i + 1);
            for (i, item) in right.drain(..).enumerate() {
                spans.insert(at + i, item);
            }
        }
        let used: usize = spans
            .iter()
            .chain(right.iter())
            .map(|(s, _)| s.width())
            .sum();
        let pad = (width as usize).saturating_sub(used);
        spans.push((Span::styled(" ".repeat(pad), base), None));
        spans.extend(right);
        spans
    }

    fn draw_status(&self, f: &mut ratatui::Frame, area: Rect) {
        let base = Style::default().bg(Color::Indexed(235)).fg(Color::Gray);
        let spans: Vec<Span> = self
            .status_spans(area.width)
            .into_iter()
            .map(|(s, _)| s)
            .collect();
        f.render_widget(Paragraph::new(Line::from(spans)).style(base), area);
    }

    /// What is at column `x` of the status bar.
    fn status_hit(&self, x: u16) -> Option<Hit> {
        let mut at = 0usize;
        for (span, hit) in self.status_spans(self.size.0) {
            let w = span.width();
            if (x as usize) >= at && (x as usize) < at + w {
                return hit;
            }
            at += w;
        }
        None
    }

    /// Popup geometry: (outer rect, inner rect), centred on the screen.
    fn popup_rect(&self, w: u16, h: u16) -> (Rect, Rect) {
        let (fw, fh) = self.size;
        let w = w.min(fw.saturating_sub(2));
        let h = h.min(fh.saturating_sub(2));
        let r = Rect::new(fw.saturating_sub(w) / 2, fh.saturating_sub(h) / 2, w, h);
        let inner = Rect::new(
            r.x + 1,
            r.y + 1,
            r.width.saturating_sub(2),
            r.height.saturating_sub(2),
        );
        (r, inner)
    }

    fn workspaces_popup(&self) -> (Rect, Rect) {
        let rows = self.session.workspaces.len()
            + self.session.sleeping.len()
            + 1
            + self.ws_actions().len();
        self.popup_rect(60, (rows as u16 + 2).max(6))
    }

    fn needs_you_popup(&self) -> (Rect, Rect) {
        self.popup_rect(90, (self.needs_you().len() as u16 * 2 + 4).max(6))
    }

    fn prompt_popup(&self, p: &Prompt) -> (Rect, Rect) {
        // A confirmation's text wraps on a phone: room for it above the buttons.
        let h = if matches!(p, Prompt::ConfirmClose(_)) {
            10
        } else {
            8
        };
        self.popup_rect(76, h)
    }

    /// First row of the workspace list shown: keeps the selection visible when the list is
    /// taller than the screen (rows: workspaces, a blank row, the action rows).
    fn workspaces_offset(&self, sel: usize) -> usize {
        let (_, inner) = self.workspaces_popup();
        let n = self.session.workspaces.len() + self.session.sleeping.len();
        let row = if sel < n { sel } else { sel + 1 };
        (row + 1).saturating_sub(inner.height as usize)
    }

    fn comms_popup(&self) -> (Rect, Rect) {
        self.popup_rect(self.size.0.saturating_sub(8), self.size.1.saturating_sub(4))
    }

    fn popup(&self, f: &mut ratatui::Frame, title: &str, w: u16, h: u16) -> Rect {
        let (r, inner) = self.popup_rect(w, h);
        f.render_widget(Clear, r);
        f.render_widget(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Blue))
                .title(format!(" {title} ")),
            r,
        );
        inner
    }

    fn help_text(&self) -> String {
        let p = prefix_name(self.prefix);
        if self.size.0 < 72 {
            return format!("Prefix: {p}, then a key\n↑/↓ or wheel: scroll\nEsc or tap: close\n\nw  workspaces / close\nc  new shell tab\nA  new agent tab\na  questions for you\nm  messages\nn/p  next/previous tab\n1-9  select tab\nv  split right\ns  split down\nh/j/k/l  move focus\nz  zoom pane\nx  close pane\n&  close tab\nN  new workspace\n( / )  next workspace\n$  rename workspace\nS  sleep workspace\n,  rename tab\nH/J/K/L  resize split\nb  sidebar on/off\nt  take control\nd  detach (keep running)\n{p} {p}  send prefix");
        }
        format!(
            "All commands: {p} then the key.\n\n\
             c      new tab (shell)          A   new agent tab (claude, codex, …)\n\
             v / %  split right              s / \"  split down\n\
             h j k l / arrows  move focus    H J K L   resize\n\
             z      zoom pane                x   close pane (kills it)
             &      close tab                (workspaces: close from the w list)\n\
             n / p  next / previous tab      1-9 go to tab\n\
             w      workspaces               ( / )  previous / next workspace\n\
             N      new workspace (cwd)      $   rename workspace   ,  rename tab\n\
             S      sleep workspace (agents end, resume on wake; wake from the w list)\n\
             a      needs you: questions + blocked agents\n\
             m      messages (timeline, write @agent text)\n\
             b      sidebar on/off           t   take control of the pane\n\
             d      detach (everything keeps running)\n\
             {p} {p}  send {p} to the pane\n\n\
             ↑/↓ scroll; Esc or any other key closes."
        )
    }

    fn help_lines(&self, width: u16) -> Vec<Line<'static>> {
        let width = usize::from(width.max(1));
        let mut lines = Vec::new();
        for source in self.help_text().lines() {
            let mut row = String::new();
            let mut used = 0;
            for c in source.chars() {
                let n = Span::raw(c.to_string()).width();
                if used + n > width && !row.is_empty() {
                    lines.push(Line::from(std::mem::take(&mut row)));
                    used = 0;
                }
                row.push(c);
                used += n;
            }
            lines.push(Line::from(row));
        }
        lines
    }

    fn help_max_scroll(&self) -> u16 {
        let (_, inner) = self.popup_rect(72, 22);
        self.help_lines(inner.width)
            .len()
            .saturating_sub(inner.height as usize)
            .min(u16::MAX as usize) as u16
    }

    fn draw_help(&self, f: &mut ratatui::Frame) {
        let r = self.popup(f, "help ↑↓ / Esc", 72, 22);
        f.render_widget(
            Paragraph::new(self.help_lines(r.width))
                .scroll((self.help_scroll.min(self.help_max_scroll()), 0)),
            r,
        );
    }

    fn draw_workspaces(&self, f: &mut ratatui::Frame, sel: usize) {
        let (outer, _) = self.workspaces_popup();
        let r = self.popup(
            f,
            "workspaces — tap / Enter / 1-9, Esc",
            outer.width,
            outer.height,
        );
        let lines: Vec<Line> = self
            .session
            .workspaces
            .iter()
            .enumerate()
            .map(|(i, w)| {
                let (mark, color) = status_mark(self.ws_status(w));
                let style = if i == sel {
                    Style::default().bg(Color::Blue).fg(Color::White)
                } else {
                    Style::default()
                };
                Line::from(vec![
                    Span::styled(format!(" {mark} "), Style::default().fg(color)),
                    Span::styled(
                        format!(
                            "{} {:<20} {} tab(s)  {} queued  {}",
                            i + 1,
                            w.label,
                            w.tabs.len(),
                            self.tasks
                                .iter()
                                .filter(|t| t.state == "queued"
                                    && t.target.split('@').next() == Some(w.label.as_str()))
                                .count(),
                            w.cwd
                        ),
                        style,
                    ),
                ])
            })
            .collect();
        let awake = self.session.workspaces.len();
        let mut lines = lines;
        for (j, s) in self.session.sleeping.iter().enumerate() {
            let style = if awake + j == sel {
                Style::default().bg(Color::Blue).fg(Color::White)
            } else {
                Style::default().fg(Color::DarkGray)
            };
            let agents = s.agents().count();
            lines.push(Line::from(vec![
                Span::styled(" ☾ ", Style::default().fg(Color::Cyan)),
                Span::styled(
                    format!(
                        "  {:<20} asleep · {} agent(s) · Enter wakes  {}",
                        s.workspace.label, agents, s.workspace.cwd
                    ),
                    style,
                ),
            ]));
        }
        let n = awake + self.session.sleeping.len();
        lines.push(Line::from(""));
        for (i, (label, _)) in self.ws_actions().iter().enumerate() {
            let style = if sel == n + i {
                Style::default().bg(Color::Blue).fg(Color::White)
            } else if label.starts_with('×') || label.starts_with('↻') {
                Style::default().fg(Color::Red)
            } else {
                Style::default().fg(Color::Cyan)
            };
            lines.push(Line::from(Span::styled(format!("   {label}"), style)));
        }
        let skip = self.workspaces_offset(sel);
        let lines: Vec<Line> = lines.into_iter().skip(skip).collect();
        f.render_widget(Paragraph::new(lines), r);
    }

    /// The action rows under the workspaces in the workspace list (tappable on a phone);
    /// the close rows act on the workspace / tab on screen.
    fn ws_actions(&self) -> Vec<(String, WsAction)> {
        let mut v = vec![
            ("+ new workspace…".to_string(), WsAction::NewWorkspace),
            ("+ new tab (shell)".to_string(), WsAction::NewTab),
            ("+ new agent tab…".to_string(), WsAction::NewAgent),
        ];
        if let Some(w) = self.current_ws() {
            if let Some(t) = w.tabs.get(w.active_tab) {
                v.push((format!("× close tab {}…", t.label), WsAction::CloseTab));
            }
            v.push((
                format!("☾ sleep workspace {}…", w.label),
                WsAction::SleepWorkspace,
            ));
            v.push((
                format!("× close workspace {}…", w.label),
                WsAction::CloseWorkspace,
            ));
        }
        v.push(("↻ restart orchd…".to_string(), WsAction::RestartDaemon));
        v
    }

    fn closing_text(&self, c: &Closing) -> String {
        let n = |panes: usize| {
            if panes == 1 {
                "its pane is".to_string()
            } else {
                format!("its {panes} panes are")
            }
        };
        match c {
            Closing::Pane(p) => format!("Kill {p} and close it?"),
            Closing::Tab(ws, tab) => match self
                .session
                .workspace(ws)
                .and_then(|w| Some((w, w.tabs.iter().find(|t| &t.id == tab)?)))
            {
                Some((w, t)) => format!(
                    "Close tab {} of {}?\n{} killed.",
                    t.label,
                    w.label,
                    cap(n(t.root.panes().len()))
                ),
                None => "That tab is gone already.".into(),
            },
            Closing::Workspace(ws) => match self.session.workspace(ws) {
                Some(w) => format!(
                    "Close workspace {}?\nAll {} tab(s) close, {} killed.",
                    w.label,
                    w.tabs.len(),
                    n(w.tabs.iter().map(|t| t.root.panes().len()).sum())
                ),
                None => "That workspace is gone already.".into(),
            },
            Closing::Sleep(ws, None) => match self.session.workspace(ws) {
                Some(w) => {
                    let panes: Vec<String> = w.tabs.iter().flat_map(|t| t.root.panes()).collect();
                    let agents = panes
                        .iter()
                        .filter(|p| self.panes.get(*p).is_some_and(|i| i.agent.is_some()))
                        .count();
                    format!(
                        "Put workspace {} to sleep?\nIts {} pane(s) end ({agents} agent(s) resume on wake;\nshells come back fresh). Wake it from this list.",
                        w.label,
                        panes.len()
                    )
                }
                None => "That workspace is gone already.".into(),
            },
            Closing::Sleep(ws, Some(reason)) => format!(
                "{} is busy:\n{reason}\nSleep anyway? Busy work is interrupted.",
                self.session
                    .workspace(ws)
                    .map_or(ws.as_str(), |w| w.label.as_str())
            ),
            Closing::Daemon => format!(
                "Restart orchd (the installed version)?\nWorkspaces and tabs come back; the {} running\nprogram(s) start again in their folders\n(claude / codex continue their last chat).",
                self.panes.len()
            ),
        }
    }

    fn close(&mut self, c: Closing) {
        self.scroll = None;
        match c {
            Closing::Pane(pane) => self.ui("close", UiOp::ClosePane { pane }),
            Closing::Tab(workspace, tab) => {
                let index = self
                    .session
                    .workspace(&workspace)
                    .and_then(|w| w.tabs.iter().position(|t| t.id == tab));
                match index {
                    Some(index) => self.ui(
                        "close tab",
                        UiOp::CloseTab {
                            workspace,
                            index,
                            tab: Some(tab),
                        },
                    ),
                    None => self.flash("that tab is gone already"),
                }
            }
            Closing::Workspace(workspace) => {
                self.ui("close workspace", UiOp::CloseWorkspace { workspace })
            }
            Closing::Sleep(workspace, reason) => {
                self.sleep_req = Some(workspace.clone());
                self.flash("putting it to sleep…");
                self.ui(
                    "sleep",
                    UiOp::SleepWorkspace {
                        workspace,
                        force: reason.is_some(),
                        dry_run: false,
                    },
                );
            }
            Closing::Daemon => {
                self.restarting = true;
                self.flash("restarting orchd…");
                let (connector, tx) = (self.connector.clone(), self.tx.clone());
                tokio::spawn(async move {
                    let fail = |e: String| {
                        let _ = tx.send(Msg::Reply {
                            what: "restart".into(),
                            result: Err(e),
                        });
                    };
                    match connector.connect().await {
                        Ok(mut c) => {
                            // orchd refuses (and keeps running) when it can't save the layout.
                            if let Err(orch_proto::client::ClientError::Remote(e)) =
                                c.request(&Request::StopDaemon { restart: true }).await
                            {
                                return fail(e.message);
                            }
                        }
                        Err(e) => return fail(e.to_string()),
                    }
                    // Wait until the old orchd is gone (it removes its socket first), so the
                    // restarted TUI starts a new one instead of reaching the one shutting down.
                    let mut gone = false;
                    for _ in 0..100 {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        match connector.local_socket() {
                            Some(p) => {
                                if orch_proto::client::Conn::unix(p).await.is_err() {
                                    gone = true;
                                    break;
                                }
                            }
                            None => {
                                tokio::time::sleep(Duration::from_secs(2)).await;
                                gone = true;
                                break;
                            }
                        }
                    }
                    if gone {
                        let _ = tx.send(Msg::Restart);
                    } else {
                        fail("orchd did not stop within 10 s".into());
                    }
                });
            }
        }
    }

    /// Runs a workspace-list row: a workspace, or one of [`Self::ws_actions`] below them.
    fn workspace_row(&mut self, sel: usize) -> Mode {
        let awake = self.session.workspaces.len();
        let n = awake + self.session.sleeping.len();
        if let Some(id) = self.session.workspaces.get(sel).map(|w| w.id.clone()) {
            self.show_workspace(id);
            return Mode::Normal;
        }
        if let Some(id) = sel
            .checked_sub(awake)
            .and_then(|j| self.session.sleeping.get(j))
            .map(|s| s.workspace.id.clone())
        {
            self.flash("waking…");
            self.wake_req = Some(id.clone());
            self.ui("wake", UiOp::WakeWorkspace { workspace: id });
            return Mode::Normal;
        }
        let action = sel
            .checked_sub(n)
            .and_then(|i| self.ws_actions().get(i).map(|(_, a)| *a));
        match action {
            Some(WsAction::NewWorkspace) => Mode::Prompt(
                Prompt::NewWorkspace,
                self.current_ws().map(|w| w.cwd.clone()).unwrap_or_default(),
            ),
            Some(WsAction::NewTab) => {
                self.new_tab();
                Mode::Normal
            }
            Some(WsAction::NewAgent) => Mode::Prompt(Prompt::NewAgent, "claude".into()),
            Some(WsAction::RestartDaemon) => {
                Mode::Prompt(Prompt::ConfirmClose(Closing::Daemon), String::new())
            }
            Some(WsAction::CloseTab) => match self.current_ws() {
                Some(w) => Mode::Prompt(
                    Prompt::ConfirmClose(Closing::Tab(
                        w.id.clone(),
                        w.tabs
                            .get(w.active_tab)
                            .map(|t| t.id.clone())
                            .unwrap_or_default(),
                    )),
                    String::new(),
                ),
                None => Mode::Normal,
            },
            Some(WsAction::SleepWorkspace) => match self.current_ws() {
                Some(w) => Mode::Prompt(
                    Prompt::ConfirmClose(Closing::Sleep(w.id.clone(), None)),
                    String::new(),
                ),
                None => Mode::Normal,
            },
            Some(WsAction::CloseWorkspace) => match self.current_ws() {
                Some(w) => Mode::Prompt(
                    Prompt::ConfirmClose(Closing::Workspace(w.id.clone())),
                    String::new(),
                ),
                None => Mode::Normal,
            },
            _ => Mode::Normal,
        }
    }

    fn new_tab(&mut self) {
        let Some(ws) = self.current_ws().map(|w| w.id.clone()) else {
            self.flash("no workspace yet: create one first");
            return;
        };
        let spawn = self.spawn_here(Vec::new());
        self.hold_input = Some((Instant::now(), false));
        self.ui(
            "new tab",
            UiOp::NewTab {
                workspace: ws,
                spawn,
            },
        );
    }

    fn draw_needs_you(&self, f: &mut ratatui::Frame, sel: usize) {
        let items = self.needs_you();
        let (outer, _) = self.needs_you_popup();
        let r = self.popup(
            f,
            "needs you — tap / Enter answers, Esc",
            outer.width,
            outer.height,
        );
        if items.is_empty() {
            f.render_widget(Paragraph::new(" Nothing waits for you. ✓"), r);
            return;
        }
        let lines: Vec<Line> = items
            .iter()
            .enumerate()
            .map(|(i, (label, _, _))| {
                let style = if i == sel {
                    Style::default().bg(Color::Blue).fg(Color::White)
                } else {
                    Style::default()
                };
                // One row each (the full text is in the answer prompt): taps map 1:1 to rows.
                let label = truncate(
                    &label.replace('\n', " "),
                    (r.width as usize).saturating_sub(1),
                );
                Line::from(Span::styled(format!(" {label}"), style))
            })
            .collect();
        f.render_widget(Paragraph::new(lines), r);
    }

    fn draw_comms(&self, f: &mut ratatui::Frame, input: &str) {
        let (outer, _) = self.comms_popup();
        let r = self.popup(
            f,
            "messages — @agent text + Enter, Esc",
            outer.width,
            outer.height,
        );
        let h = r.height.saturating_sub(2) as usize;
        let lines: Vec<Line> = self
            .messages
            .iter()
            .rev()
            .take(h)
            .rev()
            .map(|m| {
                let tag = match (m.kind.as_str(), m.question) {
                    ("ask", Some(q)) => format!(" ❓#{q}"),
                    ("answer", Some(q)) => format!(" ✅#{q}"),
                    _ => String::new(),
                };
                Line::from(vec![
                    Span::styled(
                        format!("{} ", crate::bus::clock(m.ts_ms)),
                        Style::default().fg(Color::DarkGray),
                    ),
                    Span::styled(
                        m.from.clone(),
                        Style::default().add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(format!(" → {}{tag}: ", m.to)),
                    Span::raw(m.text.replace('\n', " ")),
                ])
            })
            .collect();
        f.render_widget(
            Paragraph::new(lines),
            Rect::new(r.x, r.y, r.width, r.height.saturating_sub(2)),
        );
        let agents: Vec<String> = self.agents.iter().map(|a| a.name.clone()).collect();
        f.render_widget(
            Paragraph::new(vec![
                Line::from(Span::styled(
                    format!(" agents: {}", agents.join(", ")),
                    Style::default().fg(Color::DarkGray),
                )),
                Line::from(vec![
                    Span::styled(" › ", Style::default().fg(Color::Blue)),
                    Span::raw(input.to_string()),
                ]),
            ]),
            Rect::new(r.x, r.y + r.height.saturating_sub(2), r.width, 2),
        );
        f.set_cursor_position((
            r.x + 3 + input.chars().count() as u16,
            r.y + r.height.saturating_sub(1),
        ));
    }

    fn draw_prompt(&self, f: &mut ratatui::Frame, p: &Prompt, input: &str) {
        let (title, hint) = match p {
            Prompt::NewWorkspace => ("new workspace", "directory:".to_string()),
            Prompt::NewAgent => ("new agent tab", "command (claude, codex, …):".to_string()),
            Prompt::RenameTab => ("rename tab", "name:".to_string()),
            Prompt::RenameWorkspace => ("rename workspace", "name:".to_string()),
            Prompt::ConfirmClose(c) => (
                match c {
                    Closing::Daemon => "restart",
                    Closing::Sleep(..) => "sleep",
                    _ => "close",
                },
                self.closing_text(c),
            ),
            Prompt::Answer(id) => {
                let q = self.questions.iter().find(|q| q.id == *id);
                let opts = q
                    .map(|q| {
                        q.options
                            .iter()
                            .enumerate()
                            .map(|(i, o)| format!("{}) {o}", i + 1))
                            .collect::<Vec<_>>()
                            .join("   ")
                    })
                    .unwrap_or_default();
                (
                    "answer",
                    format!(
                        "{}\n{}\nanswer (number = option):",
                        q.map(|q| format!("{}: {}", q.from, q.text))
                            .unwrap_or_default(),
                        opts
                    ),
                )
            }
        };
        let (outer, _) = self.prompt_popup(p);
        let r = self.popup(f, title, outer.width, outer.height);
        let mut lines: Vec<Line> = hint.lines().map(|l| Line::from(l.to_string())).collect();
        let mut text_area = r;
        if matches!(p, Prompt::ConfirmClose(_)) {
            // Buttons on the last row (tappable; y / Enter and n / Esc work too).
            f.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(CLOSE_YES, Style::default().bg(Color::Red).fg(Color::White)),
                    Span::raw("   "),
                    Span::styled(
                        CLOSE_NO,
                        Style::default().bg(Color::Indexed(238)).fg(Color::White),
                    ),
                ])),
                Rect::new(r.x, r.y + r.height.saturating_sub(1), r.width, 1),
            );
            // The text never covers the buttons, however much it wraps.
            text_area.height = r.height.saturating_sub(1);
        } else {
            lines.push(Line::from(vec![
                Span::styled("› ", Style::default().fg(Color::Blue)),
                Span::raw(input.to_string()),
            ]));
            let y = r.y + lines.len() as u16 - 1;
            f.set_cursor_position((r.x + 2 + input.chars().count() as u16, y));
        }
        f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), text_area);
    }
}

fn cap(s: String) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => s,
    }
}

fn contains(r: Rect, x: u16, y: u16) -> bool {
    x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(n.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

fn expand_home(p: &str) -> String {
    match (p.strip_prefix('~'), std::env::var("HOME")) {
        (Some(rest), Ok(home)) => format!("{home}{rest}"),
        _ => p.to_string(),
    }
}

/// Line editing for overlay inputs: printable text, Backspace, Ctrl-U.
fn edit_line(input: &mut String, key: &[u8]) {
    match key {
        [0x7f] | [0x08] => {
            input.pop();
        }
        [0x15] => input.clear(),
        k if k.first().is_some_and(|b| *b >= 0x20 && *b != 0x7f) => {
            if let Ok(s) = std::str::from_utf8(k) {
                input.push_str(s);
            }
        }
        _ => {}
    }
}

pub enum Token {
    Key(Vec<u8>),
    /// (raw bytes incl. markers, pasted text)
    Paste(Vec<u8>, String),
    Mouse(Mouse),
}

/// An SGR mouse report: `btn` as sent (64/65 = wheel up/down, +32 = motion), 0-based cell.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mouse {
    pub btn: u16,
    pub x: u16,
    pub y: u16,
    pub press: bool,
}

impl Mouse {
    fn parse(key: &[u8]) -> Option<Mouse> {
        let body = key.strip_prefix(b"\x1b[<")?;
        let (last, body) = body.split_last()?;
        let press = match last {
            b'M' => true,
            b'm' => false,
            _ => return None,
        };
        let mut it = std::str::from_utf8(body).ok()?.split(';');
        let mut num = || it.next()?.parse::<u16>().ok();
        let (btn, x, y) = (num()?, num()?, num()?);
        Some(Mouse {
            btn,
            x: x.saturating_sub(1),
            y: y.saturating_sub(1),
            press,
        })
    }
    fn base(&self) -> u16 {
        self.btn & !(4 | 8 | 16)
    }
    /// Some(true) = wheel up, Some(false) = down.
    fn wheel(&self) -> Option<bool> {
        match self.base() {
            64 => Some(true),
            65 => Some(false),
            _ => None,
        }
    }
    fn left_press(&self) -> bool {
        self.press && self.base() == 0
    }
}

const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";
const MAX_PASTE: usize = 4 << 20;

/// The next complete token at the start of `b`, or `None` if `b` is an incomplete prefix
/// (wait for more input).
pub fn next_token(b: &[u8]) -> Option<(Token, usize)> {
    if b.starts_with(PASTE_START) {
        let body = &b[PASTE_START.len()..];
        return match body.windows(PASTE_END.len()).position(|w| w == PASTE_END) {
            Some(end) => {
                let n = PASTE_START.len() + end + PASTE_END.len();
                let text = String::from_utf8_lossy(&body[..end]).into_owned();
                Some((Token::Paste(b[..n].to_vec(), text), n))
            }
            // A runaway paste (no end marker) is delivered as it is rather than buffered forever.
            None if b.len() > MAX_PASTE => Some((
                Token::Paste(b.to_vec(), String::from_utf8_lossy(body).into_owned()),
                b.len(),
            )),
            None => None,
        };
    }
    if PASTE_START.starts_with(b) && b.len() > 2 {
        return None; // maybe the start of a paste marker
    }
    let n = complete_key_len(b)?;
    if let Some(m) = Mouse::parse(&b[..n]) {
        return Some((Token::Mouse(m), n));
    }
    Some((Token::Key(b[..n].to_vec()), n))
}

/// Length of a complete key at the start of `b`; `None` if it is cut off.
fn complete_key_len(b: &[u8]) -> Option<usize> {
    if b.is_empty() {
        return None;
    }
    if b[0] == 0x1b {
        if b.len() == 1 {
            return None; // ESC alone: Escape key or start of a sequence — wait briefly
        }
        return match b[1] {
            b'[' => b
                .iter()
                .enumerate()
                .skip(2)
                .find(|(_, c)| (0x40..=0x7e).contains(*c))
                .map(|(i, _)| i + 1),
            b'O' => (b.len() > 2).then_some(3),
            _ => Some(2),
        };
    }
    let n = match b[0] {
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        _ => 1,
    };
    (b.len() >= n).then_some(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_app() -> App {
        let (tx, _) = mpsc::unbounded_channel();
        App::new(
            Connector::new("/tmp/orch-unit-test-unused.sock".into(), None),
            tx,
            (80, 24),
            None,
        )
    }

    /// An app 120 columns wide that keeps its settings in `path`.
    fn app_with_settings(path: &Path) -> App {
        let (tx, _) = mpsc::unbounded_channel();
        App::new(
            Connector::new("/tmp/orch-unit-test-unused.sock".into(), None),
            tx,
            (120, 40),
            Some(path.to_path_buf()),
        )
    }

    /// A fresh folder of this test's own; never the real `~/.config`.
    fn temp_folder(name: &str) -> PathBuf {
        let nanos = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();
        let dir =
            std::env::temp_dir().join(format!("orch-tui-{name}-{}-{nanos}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    #[test]
    fn sidebar_drops_stale_bus_agents_without_a_pane() {
        let mut app = test_app();
        let now = 10 * STALE_MS;
        app.agents = [
            ("recent", now - 60_000),
            ("stale", now - STALE_MS - 1),
            ("edge", now - STALE_MS),
        ]
        .map(|(name, seen)| AgentRow {
            name: name.into(),
            kind: "claude".into(),
            pane: None,
            cwd: None,
            status: "idle".into(),
            status_text: None,
            last_seen_ms: seen,
            background: Vec::new(),
            background_overflow: false,
        })
        .into();
        let rows: Vec<String> = app
            .sidebar_lines_at(SIDEBAR_W, now)
            .iter()
            .map(|(l, _)| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        for (name, listed) in [("recent", true), ("stale", false), ("edge", true)] {
            assert_eq!(rows.iter().any(|r| r.contains(name)), listed, "{name}");
        }
    }

    #[test]
    fn empty_xdg_config_home_counts_as_unset() {
        let path = |xdg: Option<&str>, home: Option<&str>| {
            settings_path_from(xdg.map(Into::into), home.map(Into::into))
        };
        let in_xdg = Some(PathBuf::from("/x/orchtool/tui.json"));
        let in_home = Some(PathBuf::from("/h/.config/orchtool/tui.json"));
        assert_eq!(path(Some("/x"), Some("/h")), in_xdg);
        assert_eq!(path(Some(""), Some("/h")), in_home);
        assert_eq!(path(None, Some("/h")), in_home);
        assert_eq!(path(None, None), None);
        assert_eq!(path(Some(""), Some("")), None);
    }

    fn press_prefix_b(app: &mut App) {
        app.keys(vec![app.prefix, b'b']);
    }

    #[test]
    fn sidebar_is_off_by_default_at_every_width() {
        let dir = temp_folder("default");
        let mut app = app_with_settings(&dir.join("tui.json"));
        assert!(!app.sidebar);
        assert!(!app.sidebar_shown());
        for width in [40, 59, 60, 100, 200] {
            app.size = (width, 40);
            assert!(!app.sidebar_shown(), "width {width}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn prefix_b_switches_the_sidebar_and_saves_it() {
        let dir = temp_folder("toggle");
        let path = dir.join("orchtool/tui.json");
        let mut app = app_with_settings(&path);
        press_prefix_b(&mut app);
        assert!(app.sidebar);
        assert!(app.status.is_none());
        assert!(Settings::load(&path).sidebar);

        let mut next = app_with_settings(&path);
        assert!(next.sidebar);
        for (width, shown) in [(59, false), (60, true), (120, true)] {
            next.size = (width, 40);
            assert_eq!(next.sidebar_shown(), shown, "width {width}");
        }

        press_prefix_b(&mut next);
        assert!(!app_with_settings(&path).sidebar);

        next.size = (54, 40);
        press_prefix_b(&mut next);
        let flashed = next.status.as_ref().map(|(m, _)| m.as_str());
        assert_eq!(flashed, Some("sidebar on (shown from 60 columns)"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn invalid_settings_give_the_defaults_and_a_failed_save_is_flashed() {
        let dir = temp_folder("invalid");
        let path = dir.join("tui.json");
        for bad in ["not json", r#"{"sidebar": "yes"}"#, ""] {
            std::fs::write(&path, bad).unwrap();
            assert!(!app_with_settings(&path).sidebar, "{bad:?}");
        }
        // The settings folder would have to be a file: saving fails, the toggle stays.
        let mut app = app_with_settings(&path.join("tui.json"));
        press_prefix_b(&mut app);
        assert!(app.sidebar);
        assert!(app
            .status
            .as_ref()
            .is_some_and(|(m, _)| m.starts_with("sidebar setting not saved: ")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn phone_help_is_one_column_and_scrolls_to_the_last_command() {
        let mut app = test_app();
        app.size = (36, 16);
        app.mode = Mode::Help;
        assert!(app
            .help_text()
            .contains("w  workspaces / close\nc  new shell tab"));
        assert!(app.help_max_scroll() > 0);
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(36, 16)).unwrap();
        terminal.draw(|f| app.draw_help(f)).unwrap();
        for _ in 0..100 {
            app.overlay_key(b"\x1b[B");
        }
        assert!(matches!(app.mode, Mode::Help));
        assert_eq!(app.help_scroll, app.help_max_scroll());
        terminal.draw(|f| app.draw_help(f)).unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("send prefix"));
        app.overlay_mouse(Mouse {
            btn: 64,
            x: 5,
            y: 5,
            press: true,
        });
        assert_eq!(app.help_scroll, app.help_max_scroll() - 1);
        app.overlay_key(b"\x1b");
        assert!(matches!(app.mode, Mode::Normal));
    }

    #[test]
    fn split_border_is_visible_only_between_side_by_side_panes() {
        use orch_proto::layout::{Node, Tab, Workspace};
        let mut app = test_app();
        app.size = (40, 12);
        app.sidebar = false;
        app.session.workspaces.push(Workspace {
            id: "w1".into(),
            label: "test".into(),
            cwd: "/tmp".into(),
            active_tab: 0,
            tabs: vec![Tab {
                id: "t1".into(),
                label: "one".into(),
                focus: "p1".into(),
                zoomed: false,
                root: Node::Split {
                    dir: Dir::Right,
                    ratio: 0.5,
                    a: Box::new(Node::leaf("p1")),
                    b: Box::new(Node::leaf("p2")),
                },
            }],
        });
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(40, 12)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let rects = app.pane_rects();
        let gap = rects[0].1.right();
        for y in 0..11 {
            assert_eq!(terminal.backend().buffer()[(gap, y)].symbol(), "│");
        }
        app.session.workspaces[0].tabs[0].zoomed = true;
        terminal.draw(|f| app.draw(f)).unwrap();
        assert_ne!(terminal.backend().buffer()[(gap, 5)].symbol(), "│");
        let tab = &mut app.session.workspaces[0].tabs[0];
        tab.zoomed = false;
        if let Node::Split { dir, .. } = &mut tab.root {
            *dir = Dir::Down;
        }
        terminal.draw(|f| app.draw(f)).unwrap();
        let gap = app.pane_rects()[0].1.bottom();
        for x in 0..40 {
            assert_eq!(terminal.backend().buffer()[(x, gap)].symbol(), " ");
        }
    }

    #[test]
    fn forwarded_keys_wait_for_echo_but_local_ui_edits_redraw() {
        let mut app = test_app();
        // Hold pane input so the test can inspect it without any daemon or PTY.
        app.hold_input = Some((Instant::now(), false));
        assert!(!app.handle(Msg::Keys(b"hello".to_vec())).unwrap());
        assert_eq!(app.held, b"hello");
        assert!(!app
            .handle(Msg::Keys(b"\x1b[200~paste\x1b[201~".to_vec()))
            .unwrap());
        assert!(app.held.ends_with(b"\x1b[200~paste\x1b[201~"));
        assert!(app.handle(Msg::Keys(vec![app.prefix])).unwrap());
        assert!(app.handle(Msg::Keys(b"?".to_vec())).unwrap());
        assert!(matches!(app.mode, Mode::Help));
        app.mode = Mode::Comms(String::new());
        assert!(app.handle(Msg::Keys(b"edit".to_vec())).unwrap());
        assert!(matches!(&app.mode, Mode::Comms(s) if s == "edit"));
        app.mode = Mode::Normal;
        app.scroll = Some(Scroll {
            pane: "p1".into(),
            lines: Some(vec!["old".into()]),
            offset: 1,
        });
        assert!(app.handle(Msg::Keys(b"x".to_vec())).unwrap());
        assert!(app.scroll.is_none());
        assert!(!app.handle(Msg::Keys(vec![0xe7])).unwrap());
        assert!(!app.handle(Msg::Keys(vec![0x95, 0x8c])).unwrap());
        assert!(app.held.ends_with("界".as_bytes()));
    }

    fn one_tab(id: &str, label: &str, pane: &str) -> orch_proto::layout::Workspace {
        orch_proto::layout::Workspace {
            id: id.into(),
            label: label.into(),
            cwd: "/tmp".into(),
            tabs: vec![orch_proto::layout::Tab {
                id: format!("t-{id}"),
                label: "1".into(),
                root: orch_proto::layout::Node::leaf(pane),
                focus: pane.into(),
                zoomed: false,
            }],
            active_tab: 0,
        }
    }

    #[tokio::test]
    async fn sleeping_workspaces_are_listed_wake_from_the_list_and_a_refusal_offers_force() {
        let mut app = test_app();
        app.session.workspaces.push(one_tab("w1", "main", "p1"));
        app.session.sleeping.push(orch_proto::layout::Sleeping {
            workspace: one_tab("w2", "docs", "p7"),
            position: 1,
            slept_ms: 0,
            panes: Default::default(),
            wake: None,
        });
        app.ws_id = Some("w1".into());
        assert!(app
            .ws_actions()
            .iter()
            .any(|(l, a)| matches!(a, WsAction::SleepWorkspace) && l.contains("main")));
        // Rows: main, docs (asleep), a blank row, the actions.
        let (_, inner) = app.workspaces_popup();
        assert!(inner.height as usize >= 3 + app.ws_actions().len());
        assert!(matches!(app.workspace_row(1), Mode::Normal));
        assert_eq!(
            app.wake_req.as_deref(),
            Some("w2"),
            "Enter on a sleeping row wakes it"
        );
        // The first action row comes after both workspaces.
        assert!(matches!(
            app.workspace_row(2),
            Mode::Prompt(Prompt::NewWorkspace, _)
        ));
        // orchd refused the sleep as busy: the confirmation comes back as a forced one.
        app.sleep_req = Some("w1".into());
        app.reply(
            "sleep",
            Err("main is busy, nothing was done (--force puts it to sleep anyway):\n  a (p1) is working".into()),
        );
        let Mode::Prompt(Prompt::ConfirmClose(c @ Closing::Sleep(id, Some(reason))), _) = &app.mode
        else {
            panic!("no forced confirmation")
        };
        assert_eq!(id, "w1");
        assert!(reason.contains("is working"));
        assert!(app.closing_text(c).contains("Sleep anyway"));
        // Everything asleep at start: the list, not a new workspace.
        let mut app = test_app();
        app.session.sleeping.push(orch_proto::layout::Sleeping {
            workspace: one_tab("w2", "docs", "p7"),
            position: 0,
            slept_ms: 0,
            panes: Default::default(),
            wake: None,
        });
        app.pick_start_workspace();
        assert!(matches!(app.mode, Mode::Workspaces(0)));
        assert!(!app.started_ws);
    }

    #[test]
    fn decoder_waits_for_split_sequences_and_pastes() {
        assert!(next_token(b"\x1b").is_none());
        assert!(next_token(b"\x1b[").is_none());
        assert!(next_token(b"\x1b[1;5").is_none());
        assert!(next_token(&"界".as_bytes()[..2]).is_none());
        assert!(next_token(b"\x1b[20").is_none(), "could be a paste start");
        let Some((Token::Key(k), 3)) = next_token(b"\x1b[Ax") else {
            panic!()
        };
        assert_eq!(k, b"\x1b[A");
        assert!(
            next_token(b"\x1b[200~line1\nline").is_none(),
            "paste not finished"
        );
        let Some((Token::Paste(raw, text), n)) = next_token(b"\x1b[200~a\nb\x1b[201~rest") else {
            panic!()
        };
        assert_eq!(text, "a\nb");
        assert_eq!(n, raw.len());
        assert!(raw.ends_with(b"\x1b[201~"));
    }

    #[test]
    fn mouse_reports_are_decoded() {
        let Some((Token::Mouse(m), 10)) = next_token(b"\x1b[<0;5;12Mx") else {
            panic!()
        };
        assert_eq!((m.x, m.y, m.press, m.left_press()), (4, 11, true, true));
        let Some((Token::Mouse(m), _)) = next_token(b"\x1b[<64;1;1M") else {
            panic!()
        };
        assert_eq!(m.wheel(), Some(true));
        let Some((Token::Mouse(m), _)) = next_token(b"\x1b[<0;3;4m") else {
            panic!()
        };
        assert!(!m.press && !m.left_press());
        assert!(next_token(b"\x1b[<0;5;1").is_none(), "cut off");
        assert!(matches!(next_token(b"\x1b[A"), Some((Token::Key(_), 3))));
    }

    #[test]
    fn line_editing() {
        let mut s = String::from("ab");
        edit_line(&mut s, b"c");
        edit_line(&mut s, b"\x7f");
        edit_line(&mut s, "ü".as_bytes());
        assert_eq!(s, "abü");
        edit_line(&mut s, b"\x15");
        assert!(s.is_empty());
    }
}
