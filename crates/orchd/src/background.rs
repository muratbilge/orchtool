//! Background work per pane: the subagents, background shells, … an agent's hook reported as
//! running (`pane.background`). In memory only, on the `Pane`: it goes with the pane (exit,
//! sleep, wake, restart all make new panes).
//!
//! Each entry belongs to the reporting session (the hook payload's `session_id`; "" without
//! one): `set`, `end` and `clear` touch only that session's entries, so a nested `claude -p` in
//! the same pane can't clear the outer session's work. Reports can arrive out of order, so:
//! an ended id is remembered (a later snapshot does not bring it back), and a snapshot does not
//! drop a subagent that started moments ago (that snapshot may be older than the start).
//!
//! Bounded: at most [`MAX_TASKS`] entries; what does not fit is never dropped silently but
//! marks the session as overflowing, which blocks a sleep like a listed task. An entry nobody
//! confirmed (start, or a snapshot listing it) for [`MAX_AGE_MS`] expires.

use orch_proto::api::{BackgroundOp, BackgroundTask};
use std::collections::{HashMap, VecDeque};

/// Entries kept per pane; beyond it the session is marked as overflowing.
pub const MAX_TASKS: usize = 32;
/// Longer ids are refused (Claude's are ~17 characters).
pub const MAX_ID: usize = 128;
/// Labels are cut to this many characters (with "…").
pub const MAX_LABEL: usize = 80;
const MAX_KIND: usize = 16;
/// Sessions tracked per pane (their ids are bounded like task ids).
const MAX_SESSIONS: usize = 16;
/// Ended ids remembered per pane.
pub const MAX_TOMBSTONES: usize = 64;
/// A snapshot keeps a subagent that started less than this long ago, although it does not
/// list it: the snapshot may have been taken before the start.
pub const YOUNG_MS: i64 = 10_000;
/// An entry nobody confirmed for a day is dropped: a lost `end` must not block a sleep forever.
pub const MAX_AGE_MS: i64 = 24 * 3600 * 1000;

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

#[derive(Debug, Clone)]
struct Entry {
    session: String,
    task: BackgroundTask,
    /// When a start or a snapshot last said it runs (expiry); `task.since_ms` is the start.
    seen_ms: i64,
}

#[derive(Debug, Default)]
pub struct Background {
    /// Oldest start first.
    tasks: Vec<Entry>,
    /// (session, id) that ended, newest last.
    tombstones: VecDeque<(String, String)>,
    /// Sessions with more work than fits, and when that was last reported.
    overflow: HashMap<String, i64>,
    /// The pane's workspace is going to sleep: reports are refused.
    sealed: bool,
}

/// The report was refused: the pane is being put to sleep.
#[derive(Debug, PartialEq, Eq)]
pub struct Sealed;

/// A usable id: trimmed, nonempty, printable, at most [`MAX_ID`] bytes.
fn clean_id(id: &str) -> Option<String> {
    let id = id.trim();
    (!id.is_empty() && id.len() <= MAX_ID && !id.chars().any(char::is_control))
        .then(|| id.to_string())
}

fn clean_kind(kind: &str) -> String {
    let k: String = kind
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(MAX_KIND)
        .collect::<String>()
        .to_ascii_lowercase();
    if k.is_empty() {
        "other".into()
    } else {
        k
    }
}

/// One line of plain text: the first nonempty line, control characters and runs of blanks
/// turned into single spaces, cut to [`MAX_LABEL`] characters.
pub fn clean_label(label: &str) -> String {
    let line = label
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let words: Vec<&str> = line
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|w| !w.is_empty())
        .collect();
    let one = words.join(" ");
    if one.chars().count() <= MAX_LABEL {
        return one;
    }
    let mut cut: String = one.chars().take(MAX_LABEL - 1).collect();
    cut.push('…');
    cut
}

fn clean(t: BackgroundTask, since_ms: i64) -> Option<BackgroundTask> {
    Some(BackgroundTask {
        id: clean_id(&t.id)?,
        kind: clean_kind(&t.kind),
        label: clean_label(&t.label),
        since_ms,
    })
}

impl Background {
    /// Applies `session`'s report; true when what clients see changed.
    pub fn apply(&mut self, session: &str, op: BackgroundOp, now: i64) -> Result<bool, Sealed> {
        if self.sealed {
            return Err(Sealed);
        }
        // A session id is bounded like a task id; a bad one is the anonymous session.
        let session = clean_id(session).unwrap_or_default();
        let known =
            self.tasks.iter().any(|e| e.session == session) || self.overflow.contains_key(&session);
        // Too many sessions: a new one's work can't be kept, only marked (it still blocks).
        let full = !known && {
            let sessions: std::collections::HashSet<&str> = self
                .tasks
                .iter()
                .map(|e| e.session.as_str())
                .chain(self.overflow.keys().map(String::as_str))
                .collect();
            sessions.len() >= MAX_SESSIONS
        };
        let before = self.view(now);
        match op {
            BackgroundOp::Clear {} => {
                self.tasks.retain(|e| e.session != session);
                self.tombstones.retain(|(s, _)| *s != session);
                self.overflow.remove(&session);
            }
            BackgroundOp::End { id } => {
                let id = id.trim().to_string();
                self.tasks
                    .retain(|e| !(e.session == session && e.task.id == id));
                if clean_id(&id).is_some() && !self.tombstoned(&session, &id) {
                    if self.tombstones.len() >= MAX_TOMBSTONES {
                        self.tombstones.pop_front();
                    }
                    self.tombstones.push_back((session.clone(), id));
                }
            }
            BackgroundOp::Start { task } => {
                if let Some(t) = clean(task, now) {
                    let len = self.tasks.len();
                    // A fresh start reopens an id that ended before.
                    self.tombstones
                        .retain(|(s, i)| !(*s == session && *i == t.id));
                    match self
                        .tasks
                        .iter_mut()
                        .find(|e| e.session == session && e.task.id == t.id)
                    {
                        Some(e) => {
                            e.task.kind = t.kind;
                            e.task.label = t.label;
                            e.seen_ms = now;
                        }
                        None if len >= MAX_TASKS || full => {
                            self.overflow.insert(session.clone(), now);
                        }
                        None => self.tasks.push(Entry {
                            session: session.clone(),
                            task: t,
                            seen_ms: now,
                        }),
                    }
                }
            }
            BackgroundOp::Set { tasks } => self.set(&session, tasks, now, full),
        }
        self.expire(now);
        Ok(self.view(now) != before)
    }

    fn set(&mut self, session: &str, tasks: Vec<BackgroundTask>, now: i64, full: bool) {
        let (mine, others): (Vec<Entry>, Vec<Entry>) =
            self.tasks.drain(..).partition(|e| e.session == session);
        let mut next: Vec<Entry> = Vec::new();
        for t in tasks {
            let Some(mut t) = clean(t, now) else { continue };
            if next.iter().any(|e| e.task.id == t.id) || self.tombstoned(session, &t.id) {
                continue;
            }
            if let Some(old) = mine.iter().find(|e| e.task.id == t.id) {
                t.since_ms = old.task.since_ms;
            }
            next.push(Entry {
                session: session.into(),
                task: t,
                seen_ms: now,
            });
        }
        // Not listed but started moments ago: this snapshot may be older than that start.
        for e in mine {
            let young = e.task.kind == "subagent" && now - e.task.since_ms < YOUNG_MS;
            if young && !next.iter().any(|x| x.task.id == e.task.id) {
                next.push(e);
            }
        }
        next.sort_by_key(|e| e.task.since_ms);
        let room = if full {
            0
        } else {
            MAX_TASKS.saturating_sub(others.len())
        };
        if next.len() > room {
            next.truncate(room);
            self.overflow.insert(session.into(), now);
        } else {
            self.overflow.remove(session);
        }
        self.tasks = others;
        self.tasks.extend(next);
        self.tasks.sort_by_key(|e| e.task.since_ms);
    }

    fn tombstoned(&self, session: &str, id: &str) -> bool {
        self.tombstones.iter().any(|(s, i)| s == session && i == id)
    }

    fn expire(&mut self, now: i64) {
        self.tasks.retain(|e| now - e.seen_ms < MAX_AGE_MS);
        self.overflow.retain(|_, seen| now - *seen < MAX_AGE_MS);
    }

    fn view(&mut self, now: i64) -> (Vec<BackgroundTask>, bool) {
        (self.current(now), self.overflowing(now))
    }

    /// What runs now (expired entries dropped), oldest first.
    pub fn current(&mut self, now: i64) -> Vec<BackgroundTask> {
        self.expire(now);
        self.tasks.iter().map(|e| e.task.clone()).collect()
    }

    /// More background work runs than is listed.
    pub fn overflowing(&mut self, now: i64) -> bool {
        self.expire(now);
        !self.overflow.is_empty()
    }

    /// Forgets everything (the pane's program ended).
    pub fn reset(&mut self) {
        self.tasks.clear();
        self.tombstones.clear();
        self.overflow.clear();
    }

    /// From now on reports are refused (the workspace commits to sleep); returns what runs.
    pub fn seal(&mut self, now: i64) -> (Vec<BackgroundTask>, bool) {
        self.sealed = true;
        self.view(now)
    }

    pub fn unseal(&mut self) {
        self.sealed = false;
    }
}

/// "2 background tasks running (subagent Explore, shell `npm test` for 3 min)", or with
/// `overflow` "more background work than orchd lists (…)".
pub fn describe(tasks: &[BackgroundTask], overflow: bool, now: i64) -> String {
    let what: Vec<String> = tasks.iter().map(|t| one(t, now)).collect();
    if overflow {
        return format!(
            "more background work running than orchd lists ({}{})",
            what.join(", "),
            if what.is_empty() { "" } else { ", …" }
        );
    }
    format!(
        "{} background task{} running ({})",
        tasks.len(),
        if tasks.len() == 1 { "" } else { "s" },
        what.join(", ")
    )
}

fn one(t: &BackgroundTask, now: i64) -> String {
    let label = match (t.kind.as_str(), t.label.is_empty()) {
        (_, true) => String::new(),
        ("shell", false) => format!(" `{}`", t.label),
        _ => format!(" {}", t.label),
    };
    format!("{}{label}{}", t.kind, age(now - t.since_ms))
}

/// " for 3 min" / " for 2 h", nothing under a minute.
fn age(ms: i64) -> String {
    let min = ms / 60_000;
    match min {
        m if m < 1 => String::new(),
        m if m < 120 => format!(" for {m} min"),
        m => format!(" for {} h", m / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(id: &str, kind: &str, label: &str) -> BackgroundTask {
        BackgroundTask {
            id: id.into(),
            kind: kind.into(),
            label: label.into(),
            since_ms: 0,
        }
    }

    fn start(id: &str, kind: &str) -> BackgroundOp {
        BackgroundOp::Start {
            task: task(id, kind, "x"),
        }
    }

    fn set(ids: &[(&str, &str)]) -> BackgroundOp {
        BackgroundOp::Set {
            tasks: ids.iter().map(|(i, k)| task(i, k, "x")).collect(),
        }
    }

    fn ids(b: &mut Background, now: i64) -> Vec<String> {
        b.current(now).into_iter().map(|t| t.id).collect()
    }

    const S: &str = "outer";

    #[test]
    fn set_start_end_clear() {
        let mut b = Background::default();
        assert_eq!(
            b.apply(
                S,
                BackgroundOp::Start {
                    task: task("a1", "subagent", "Explore")
                },
                1000
            ),
            Ok(true)
        );
        assert_eq!(b.apply(S, start("a1", "subagent"), 5000), Ok(true), "label");
        assert_eq!(
            b.current(5000)[0].since_ms,
            1000,
            "a repeated start keeps since"
        );
        // A snapshot keeps the since of what it already knew, adds the rest.
        b.apply(S, set(&[("s1", "shell"), ("a1", "subagent")]), 70_000)
            .unwrap();
        let now = b.current(70_000);
        assert_eq!(
            now.iter()
                .map(|t| (t.id.as_str(), t.since_ms))
                .collect::<Vec<_>>(),
            [("a1", 1000), ("s1", 70_000)]
        );
        assert_eq!(
            b.apply(S, BackgroundOp::End { id: "a1".into() }, 80_000),
            Ok(true)
        );
        assert_eq!(
            b.apply(S, BackgroundOp::End { id: "nope".into() }, 80_000),
            Ok(false)
        );
        assert_eq!(ids(&mut b, 80_000), ["s1"]);
        assert_eq!(b.apply(S, set(&[]), 90_000), Ok(true));
        assert!(b.current(90_000).is_empty());
        b.apply(S, start("x", ""), 90_000).unwrap();
        assert_eq!(b.current(90_000)[0].kind, "other");
        assert_eq!(b.apply(S, BackgroundOp::Clear {}, 90_000), Ok(true));
        assert!(b.current(90_000).is_empty());
    }

    /// A nested session (a `claude -p` run inside the pane) touches only its own entries.
    #[test]
    fn sessions_own_their_entries() {
        let mut b = Background::default();
        b.apply(S, start("outer-sub", "subagent"), 0).unwrap();
        b.apply("nested", start("n1", "shell"), 0).unwrap();
        b.apply("nested", set(&[]), 60_000).unwrap();
        b.apply(
            "nested",
            BackgroundOp::End {
                id: "outer-sub".into(),
            },
            60_000,
        )
        .unwrap();
        b.apply("nested", BackgroundOp::Clear {}, 60_000).unwrap();
        assert_eq!(ids(&mut b, 60_000), ["outer-sub"]);
        b.apply("", start("anon", "shell"), 60_000).unwrap();
        b.apply(S, BackgroundOp::Clear {}, 60_000).unwrap();
        assert_eq!(
            ids(&mut b, 60_000),
            ["anon"],
            "no session id: its own bucket"
        );
    }

    /// Two siblings stop at once and each snapshot lists the other: neither comes back.
    #[test]
    fn ended_ids_are_not_brought_back_by_a_later_snapshot() {
        let mut b = Background::default();
        b.apply(S, start("a", "subagent"), 0).unwrap();
        b.apply(S, start("b", "subagent"), 0).unwrap();
        b.apply(S, BackgroundOp::End { id: "a".into() }, 60_000)
            .unwrap();
        b.apply(S, set(&[("a", "subagent"), ("b", "subagent")]), 60_000)
            .unwrap();
        b.apply(S, BackgroundOp::End { id: "b".into() }, 60_001)
            .unwrap();
        b.apply(S, set(&[("a", "subagent"), ("b", "subagent")]), 60_001)
            .unwrap();
        assert!(ids(&mut b, 60_001).is_empty());
        // Another session's same id is not affected; a fresh start reopens it.
        b.apply("other", set(&[("a", "subagent")]), 60_002).unwrap();
        assert_eq!(ids(&mut b, 60_002), ["a"]);
        b.apply(S, start("a", "subagent"), 60_003).unwrap();
        assert_eq!(ids(&mut b, 60_003).len(), 2);
        // Bounded, and dropped on clear.
        for i in 0..(MAX_TOMBSTONES + 10) {
            b.apply(
                S,
                BackgroundOp::End {
                    id: format!("t{i}"),
                },
                70_000,
            )
            .unwrap();
        }
        assert_eq!(b.tombstones.len(), MAX_TOMBSTONES);
        b.apply(S, BackgroundOp::Clear {}, 70_000).unwrap();
        assert!(b.tombstones.iter().all(|(s, _)| s != S));
    }

    /// A Stop snapshot taken before a SubagentStart but delivered after it.
    #[test]
    fn a_snapshot_keeps_a_subagent_started_moments_ago() {
        let mut b = Background::default();
        b.apply(S, start("new", "subagent"), 100_000).unwrap();
        b.apply(S, start("sh", "shell"), 100_000).unwrap();
        b.apply(S, set(&[]), 100_000 + YOUNG_MS - 1).unwrap();
        assert_eq!(
            ids(&mut b, 100_000 + YOUNG_MS),
            ["new"],
            "a shell is not kept"
        );
        b.apply(S, set(&[]), 100_000 + YOUNG_MS).unwrap();
        assert!(ids(&mut b, 100_000 + YOUNG_MS).is_empty());
    }

    #[test]
    fn expiry_counts_from_the_last_confirmation() {
        let mut b = Background::default();
        b.apply(S, start("old", "shell"), 0).unwrap();
        b.apply(S, start("new", "shell"), MAX_AGE_MS / 2).unwrap();
        assert_eq!(b.current(MAX_AGE_MS - 1).len(), 2);
        assert_eq!(ids(&mut b, MAX_AGE_MS), ["new"]);
        // A snapshot listing it confirms it: still shown a day after it started.
        b.apply(S, set(&[("new", "shell")]), MAX_AGE_MS).unwrap();
        let t = b.current(MAX_AGE_MS / 2 + MAX_AGE_MS)[0].clone();
        assert_eq!(t.since_ms, MAX_AGE_MS / 2, "since stays the start");
        assert!(b.current(2 * MAX_AGE_MS).is_empty());
    }

    #[test]
    fn what_does_not_fit_overflows_instead_of_vanishing() {
        let mut b = Background::default();
        for i in 0..(MAX_TASKS + 1) {
            b.apply(S, start(&format!("t{i}"), "shell"), i as i64)
                .unwrap();
        }
        assert_eq!(b.current(100).len(), MAX_TASKS);
        assert_eq!(b.current(100)[0].id, "t0", "nothing evicted");
        assert!(b.overflowing(100));
        // The listed ones end: the overflow still says there is more.
        for i in 0..MAX_TASKS {
            b.apply(
                S,
                BackgroundOp::End {
                    id: format!("t{i}"),
                },
                200,
            )
            .unwrap();
        }
        assert!(b.current(200).is_empty());
        assert!(b.overflowing(200));
        // A snapshot that fits settles it; one that does not keeps it.
        let many: Vec<(String, &str)> = (0..100).map(|i| (format!("s{i}"), "shell")).collect();
        let many: Vec<(&str, &str)> = many.iter().map(|(a, k)| (a.as_str(), *k)).collect();
        b.apply(S, set(&many), 300).unwrap();
        assert_eq!(b.current(300).len(), MAX_TASKS);
        assert!(b.overflowing(300));
        b.apply(S, set(&[("s1", "shell")]), 400).unwrap();
        assert!(!b.overflowing(400));
        b.apply(S, set(&many), 500).unwrap();
        b.apply(S, BackgroundOp::Clear {}, 600).unwrap();
        assert!(!b.overflowing(600));
        // Overflow expires like an entry.
        b.apply(S, set(&many), 700).unwrap();
        assert!(!b.overflowing(700 + MAX_AGE_MS));
        // Too many sessions: a new one only overflows.
        let mut b = Background::default();
        for i in 0..(MAX_SESSIONS + 1) {
            b.apply(&format!("s{i}"), start("x", "shell"), 0).unwrap();
        }
        assert_eq!(b.current(0).len(), MAX_SESSIONS);
        assert!(b.overflowing(0));
    }

    #[test]
    fn ids_and_text_are_clean() {
        let mut b = Background::default();
        for bad in ["", "   ", "a\u{1b}b", &"x".repeat(MAX_ID + 1)] {
            assert_eq!(b.apply(S, start(bad, "shell"), 0), Ok(false));
        }
        b.apply(
            S,
            BackgroundOp::Start {
                task: task(
                    "ok",
                    "Sub Agent!\u{7}",
                    "\n  npm\ttest \u{1b}[31m--watch\nsecond line",
                ),
            },
            0,
        )
        .unwrap();
        let t = &b.current(0)[0];
        assert_eq!(t.kind, "subagent");
        assert_eq!(t.label, "npm test [31m--watch");
        assert_eq!(clean_label(&"y".repeat(500)).chars().count(), MAX_LABEL);
        assert!(clean_label(&"y".repeat(500)).ends_with('…'));
    }

    #[test]
    fn a_sealed_pane_refuses_reports() {
        let mut b = Background::default();
        b.apply(S, start("a", "shell"), 0).unwrap();
        assert_eq!(b.seal(0).0.len(), 1);
        assert_eq!(b.apply(S, BackgroundOp::Clear {}, 0), Err(Sealed));
        assert_eq!(b.apply(S, start("b", "shell"), 0), Err(Sealed));
        b.unseal();
        assert_eq!(b.apply(S, BackgroundOp::Clear {}, 0), Ok(true));
    }

    #[test]
    fn description_names_each_task() {
        let tasks = vec![
            task("a", "subagent", "Explore"),
            task("b", "shell", "npm test"),
        ];
        assert_eq!(
            describe(&tasks, false, 3 * 60_000),
            "2 background tasks running (subagent Explore for 3 min, shell `npm test` for 3 min)"
        );
        assert_eq!(
            describe(&tasks[..1], false, 1000),
            "1 background task running (subagent Explore)"
        );
        assert_eq!(
            describe(&tasks[..1], true, 1000),
            "more background work running than orchd lists (subagent Explore, …)"
        );
    }
}
