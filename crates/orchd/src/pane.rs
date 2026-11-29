//! One pane = one program in a PTY, its terminal state and its attached clients.
//!
//! Threads per pane: a reader (PTY output → vt100, query replies), a writer (all input goes
//! through one queue so keystrokes and replies never interleave mid-sequence) and a waiter
//! (exit status). The terminal lock is only held while parsing a chunk or rendering a frame.

use crate::detect::{self, Detected};
use crate::term::Term;
use anyhow::{Context, Result};
use orch_proto::api::{NewPane, PaneInfo, PaneState, Role};
use portable_pty::{native_pty_system, ChildKiller, CommandBuilder, MasterPty, PtySize};
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::watch;

pub const DEFAULT_ROWS: u16 = 40;
pub const DEFAULT_COLS: u16 = 120;
/// Max bytes waiting to be written into one pane (a program that stops reading its input
/// must not make orchd grow without bound).
pub const INPUT_BUDGET: usize = 1024 * 1024;

pub struct Pane {
    pub id: String,
    pub name: Option<String>,
    pub argv: Vec<String>,
    pub cwd: String,
    pub created_unix: u64,
    pub pid: Option<u32>,
    pub term: Mutex<Term>,
    master: Mutex<Box<dyn MasterPty + Send>>,
    input: mpsc::Sender<Vec<u8>>,
    queued: Arc<AtomicUsize>,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    /// Bumped on every screen change.
    rev: watch::Sender<u64>,
    /// Bumped on every resize (forces full redraws).
    gen: AtomicU64,
    /// `Some(code)` once the program exited.
    exit: watch::Sender<Option<Option<u32>>>,
    /// Which client controls input + size.
    controller: watch::Sender<Option<u64>>,
    clients: Mutex<BTreeSet<u64>>,
    next_client: AtomicU64,
    /// Agent kind: from argv, or learned when an agent registers from inside this pane.
    kind: Mutex<Option<String>>,
    session_hint: Mutex<Option<(String, String)>>,
    /// Background work its agent reported (`pane.background`). A leaf lock.
    background: Mutex<crate::background::Background>,
}

impl Pane {
    /// Starts `req` in a new PTY. `note`, if any, is written onto the fresh screen before the
    /// PTY reader exists (see `Term::with_note`): the program's output can never be mid-way
    /// through a terminal sequence when the note is parsed, so the note can't become part of
    /// the title or any other parser state, only screen text.
    pub fn spawn(
        id: String,
        req: NewPane,
        scrollback: usize,
        note: Option<&str>,
    ) -> Result<Arc<Pane>> {
        let rows = req.rows.unwrap_or(DEFAULT_ROWS).max(2);
        let cols = req.cols.unwrap_or(DEFAULT_COLS).max(2);
        let pair = native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("openpty")?;
        let mut cmd = if req.argv.is_empty() {
            CommandBuilder::new_default_prog()
        } else {
            CommandBuilder::from_argv(req.argv.iter().map(Into::into).collect())
        };
        let cwd = req
            .cwd
            .clone()
            .or_else(|| std::env::var("HOME").ok())
            .unwrap_or_else(|| "/".into());
        if !std::path::Path::new(&cwd).is_dir() {
            anyhow::bail!("cwd is not a directory: {cwd}");
        }
        cmd.cwd(&cwd);
        // No environment given: orchd's own, completed from the login shell (orchd may have
        // been started from a bare SSH command whose PATH has no ~/.local/bin).
        let env = req.env.clone().unwrap_or_else(orch_proto::env::full_env);
        cmd.env_clear();
        for (k, v) in &env {
            cmd.env(k, v);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("ORCH_PANE", &id);
        let mut child = pair
            .slave
            .spawn_command(cmd)
            // The program's name only: its arguments can carry credentials and this message
            // reaches logs and clients.
            .with_context(|| {
                let exe = req.argv.first().map_or("the login shell", |a| {
                    std::path::Path::new(a)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("a program")
                });
                format!("spawn {exe}")
            })?;
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().context("pty reader")?;
        let mut writer = pair.master.take_writer().context("pty writer")?;
        let (input, input_rx) = mpsc::channel::<Vec<u8>>();
        let queued = Arc::new(AtomicUsize::new(0));
        let argv = if req.argv.is_empty() {
            vec![std::env::var("SHELL").unwrap_or_else(|_| "sh".into())]
        } else {
            req.argv.clone()
        };
        let pane = Arc::new(Pane {
            id,
            name: req.name.clone(),
            argv,
            cwd,
            created_unix: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            pid: child.process_id(),
            term: Mutex::new(Term::with_note(rows, cols, scrollback, note)),
            master: Mutex::new(pair.master),
            input,
            queued: Arc::clone(&queued),
            killer: Mutex::new(child.clone_killer()),
            rev: watch::Sender::new(0),
            gen: AtomicU64::new(0),
            exit: watch::Sender::new(None),
            controller: watch::Sender::new(None),
            clients: Mutex::new(BTreeSet::new()),
            next_client: AtomicU64::new(1),
            kind: Mutex::new(None),
            session_hint: Mutex::new(None),
            background: Mutex::new(Default::default()),
        });
        *pane.kind.lock().unwrap() = detect::agent_kind(&pane.argv).map(str::to_string);

        std::thread::Builder::new()
            .name(format!("{}-in", pane.id))
            .spawn(move || {
                for bytes in input_rx {
                    let ok = writer
                        .write_all(&bytes)
                        .and_then(|_| writer.flush())
                        .is_ok();
                    queued.fetch_sub(bytes.len(), Ordering::SeqCst);
                    if !ok {
                        break;
                    }
                }
            })?;

        // Reader and waiter hold only a Weak: a removed pane is freed even if some
        // descendant keeps the PTY open.
        let (drained_tx, drained_rx) = mpsc::channel::<()>();
        let weak: Weak<Pane> = Arc::downgrade(&pane);
        std::thread::Builder::new()
            .name(format!("{}-out", pane.id))
            .spawn(move || {
                let _drained = drained_tx; // dropped when the reader is done
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    let n = match reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    let Some(p) = weak.upgrade() else { break };
                    let replies = p.term.lock().unwrap().process(&buf[..n]);
                    if !replies.is_empty() {
                        p.write(replies);
                    }
                    p.rev.send_modify(|r| *r += 1);
                }
            })?;

        let weak: Weak<Pane> = Arc::downgrade(&pane);
        std::thread::Builder::new()
            .name(format!("{}-wait", pane.id))
            .spawn(move || {
                let code = child.wait().ok().map(|s| s.exit_code());
                // Announce the exit only after the reader parsed the last output (it ends at
                // PTY EOF). A background descendant may keep the PTY open: then give up
                // waiting after 2 s.
                let _ = drained_rx.recv_timeout(Duration::from_secs(2));
                if let Some(p) = weak.upgrade() {
                    p.exit.send_replace(Some(code));
                    p.rev.send_modify(|r| *r += 1);
                }
            })?;
        Ok(pane)
    }

    /// Queue bytes for the program. `false` = input budget exhausted (the program is not
    /// reading its input); the bytes are dropped rather than buffered without bound.
    pub fn write(&self, bytes: Vec<u8>) -> bool {
        let len = bytes.len();
        let before = self.queued.fetch_add(len, Ordering::SeqCst);
        if before + len > INPUT_BUDGET {
            self.queued.fetch_sub(len, Ordering::SeqCst);
            return false;
        }
        if self.input.send(bytes).is_err() {
            self.queued.fetch_sub(len, Ordering::SeqCst);
            return false;
        }
        true
    }

    /// Resize PTY and parser together under the terminal lock, so the reader never parses
    /// output (e.g. the program's SIGWINCH redraw) against the wrong size and concurrent
    /// resizes cannot leave PTY and parser disagreeing.
    pub fn resize(&self, rows: u16, cols: u16) {
        self.resize_inner(None, rows, cols);
    }

    /// Resize only if `client` still controls the pane (checked under the lock).
    pub fn resize_for(&self, client: u64, rows: u16, cols: u16) {
        self.resize_inner(Some(client), rows, cols);
    }

    fn resize_inner(&self, client: Option<u64>, rows: u16, cols: u16) {
        let rows = rows.max(2);
        let cols = cols.max(2);
        let mut term = self.term.lock().unwrap();
        if client.is_some_and(|c| !self.is_controller(c)) || term.size() == (rows, cols) {
            return;
        }
        let _ = self.master.lock().unwrap().resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        });
        term.set_size(rows, cols);
        self.gen.fetch_add(1, Ordering::SeqCst);
        drop(term);
        self.rev.send_modify(|r| *r += 1);
    }

    /// Signal the program's whole process group (it is a session leader in its PTY).
    pub fn signal_group(&self, sig: i32) {
        if let Some(pid) = self.pid {
            unsafe {
                libc::kill(-(pid as i32), sig);
            }
        }
    }

    pub fn size(&self) -> (u16, u16) {
        self.term.lock().unwrap().size()
    }

    pub fn gen(&self) -> u64 {
        self.gen.load(Ordering::SeqCst)
    }

    pub fn kill(&self) {
        let _ = self.killer.lock().unwrap().kill();
    }

    pub fn exit_code(&self) -> Option<Option<u32>> {
        *self.exit.borrow()
    }

    pub fn subscribe_rev(&self) -> watch::Receiver<u64> {
        self.rev.subscribe()
    }

    pub fn subscribe_exit(&self) -> watch::Receiver<Option<Option<u32>>> {
        self.exit.subscribe()
    }

    pub fn subscribe_controller(&self) -> watch::Receiver<Option<u64>> {
        self.controller.subscribe()
    }

    /// Register an attached client; returns its id and initial role.
    pub fn attach(&self, take_control: Option<bool>) -> (u64, Role) {
        let id = self.next_client.fetch_add(1, Ordering::SeqCst);
        self.clients.lock().unwrap().insert(id);
        let role = match take_control {
            Some(true) => {
                self.controller.send_replace(Some(id));
                Role::Controller
            }
            Some(false) => Role::Observer,
            None => {
                let mut became = false;
                self.controller.send_if_modified(|c| {
                    if c.is_none() {
                        *c = Some(id);
                        became = true;
                    }
                    became
                });
                if became {
                    Role::Controller
                } else {
                    Role::Observer
                }
            }
        };
        (id, role)
    }

    pub fn take_control(&self, client: u64) {
        self.controller.send_replace(Some(client));
    }

    pub fn is_controller(&self, client: u64) -> bool {
        *self.controller.borrow() == Some(client)
    }

    pub fn detach(&self, client: u64) {
        self.clients.lock().unwrap().remove(&client);
        self.controller.send_if_modified(|c| {
            if *c == Some(client) {
                *c = None;
                true
            } else {
                false
            }
        });
    }

    pub fn set_kind(&self, kind: &str) {
        *self.kind.lock().unwrap() = Some(kind.to_string());
    }

    pub fn remember_session(&self, kind: &str, id: &str) {
        if crate::conversation::uuid(id) {
            *self.session_hint.lock().unwrap() = Some((kind.into(), id.into()));
        }
    }

    pub fn session_id(&self, kind: &str) -> Option<String> {
        self.session_hint
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(k, _)| k == kind)
            .map(|(_, id)| id.clone())
    }

    pub fn kind(&self) -> Option<String> {
        self.kind.lock().unwrap().clone()
    }

    /// The agent in this pane: from its command or registration, else from its screen (an
    /// agent typed into a shell).
    pub fn agent(&self, screen: &str) -> Option<String> {
        self.kind()
            .or_else(|| detect::screen_kind(screen).map(String::from))
    }

    /// Agent status from the screen right now.
    pub fn detect(&self) -> Detected {
        if self.exit_code().is_some() {
            return Detected::Done;
        }
        let text = self.term.lock().unwrap().visible_text();
        detect::detect(&text, self.agent(&text).as_deref())
    }

    /// A job the pane's shell runs in the foreground (a build, an editor): its process group
    /// leader's pid and name. `None` when the pane's own program is in the foreground.
    pub fn foreground_job(&self) -> Option<(u32, String)> {
        let leader = self.master.lock().unwrap().process_group_leader()?;
        let leader = u32::try_from(leader).ok()?;
        if Some(leader) == self.pid {
            return None;
        }
        let name = std::fs::read_to_string(format!("/proc/{leader}/comm"))
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| format!("pid {leader}"));
        Some((leader, name))
    }

    /// The visible screen text.
    pub fn visible_text(&self) -> String {
        self.term.lock().unwrap().visible_text()
    }

    /// Applies `session`'s `pane.background` report; true when what clients see changed.
    /// Refused once the program ended or the pane's workspace commits to sleep.
    pub fn background_apply(
        &self,
        session: &str,
        op: orch_proto::api::BackgroundOp,
    ) -> Result<bool, crate::background::Sealed> {
        let mut b = self.background.lock().unwrap();
        if self.exit_code().is_some() {
            b.reset();
            return Err(crate::background::Sealed);
        }
        b.apply(session, op, crate::background::now_ms())
    }

    /// The background work running now and whether there is more than listed (overflow);
    /// none once the program exited.
    pub fn background_state(&self) -> (Vec<orch_proto::api::BackgroundTask>, bool) {
        let mut b = self.background.lock().unwrap();
        if self.exit_code().is_some() {
            b.reset();
        }
        let now = crate::background::now_ms();
        (b.current(now), b.overflowing(now))
    }

    pub fn background(&self) -> Vec<orch_proto::api::BackgroundTask> {
        self.background_state().0
    }

    /// Any background work, listed or overflowing.
    pub fn has_background(&self) -> bool {
        let (tasks, overflow) = self.background_state();
        !tasks.is_empty() || overflow
    }

    /// A sleep commits: from now on reports are refused. Returns what runs at that moment.
    pub fn background_seal(&self) -> (Vec<orch_proto::api::BackgroundTask>, bool) {
        self.background
            .lock()
            .unwrap()
            .seal(crate::background::now_ms())
    }

    pub fn background_unseal(&self) {
        self.background.lock().unwrap().unseal();
    }

    pub fn info(&self) -> PaneInfo {
        let (rows, cols, title) = {
            let t = self.term.lock().unwrap();
            let (r, c) = t.size();
            (r, c, t.title().to_string())
        };
        let exit = self.exit_code();
        let bg = self.background_state();
        PaneInfo {
            id: self.id.clone(),
            name: self.name.clone(),
            argv: self.argv.clone(),
            cwd: self.cwd.clone(),
            pid: self.pid,
            state: if exit.is_some() {
                PaneState::Exited
            } else {
                PaneState::Running
            },
            exit_code: exit.flatten(),
            rows,
            cols,
            clients: self.clients.lock().unwrap().len(),
            title,
            created_unix: self.created_unix,
            agent: self.agent(&self.visible_text()),
            limit_reset: crate::limits::info(&self.id).and_then(|(r, _)| r),
            auto_continue: crate::limits::auto_continue(&self.id, None),
            background: bg.0,
            background_overflow: bg.1,
            agent_status: match self.detect() {
                Detected::None => None,
                d => Some(
                    serde_json::to_value(d)
                        .unwrap()
                        .as_str()
                        .unwrap_or("")
                        .to_string(),
                ),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real program whose title sequence is split by a pause: the note given to `spawn` is
    /// on the screen and never in the title (`PaneInfo.title`), however the output is read.
    #[test]
    fn spawn_note_is_screen_text_never_title() {
        let req = NewPane {
            name: None,
            argv: vec![
                "sh".into(),
                "-c".into(),
                r"printf '\033]2;shell-'; sleep 0.3; printf 'end\007'; sleep 5".into(),
            ],
            cwd: Some("/".into()),
            env: None,
            rows: Some(10),
            cols: Some(80),
        };
        let p = Pane::spawn("t".into(), req, 0, Some("NOTE-TEXT\n")).unwrap();
        let t0 = std::time::Instant::now();
        while p.term.lock().unwrap().title().is_empty() {
            assert!(t0.elapsed() < Duration::from_secs(10), "no title");
            std::thread::sleep(Duration::from_millis(20));
        }
        let info = p.info();
        p.kill();
        assert_eq!(info.title, "shell-end");
        assert!(p.visible_text().contains("NOTE-TEXT"));
        assert!(!serde_json::to_string(&info).unwrap().contains("NOTE"));
    }
}
