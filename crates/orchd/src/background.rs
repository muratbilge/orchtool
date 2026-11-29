//! Background work per pane: the subagents, background shells, … an agent's hook reported as
//! running (`pane.background`). In memory only, on the `Pane`: it goes with the pane (exit,
//! sleep, wake, restart all make new panes).
//!
//! Hooks run concurrently and may arrive out of order, so:
//! - one hook event is one report, applied in one step (SubagentStop: a `set` naming `ended`);
//! - per session (payload `session_id`, "" without), newer wins by the hook's clock (`at`): an
//!   older `set` changes nothing but its `ended`; `set` / `clear` never remove an entry
//!   reported later; an ended id comes back only through a newer start;
//! - what does not fit (32 entries, 16 sessions) sets one pane-level overflow marker, which
//!   blocks a sleep; only a newer snapshot or clear leaving nothing listed, the pane's end or a
//!   day clears it. An entry nobody confirmed for [`MAX_AGE_MS`] expires.

use orch_proto::api::{BackgroundOp, BackgroundTask};
use std::collections::{HashMap, VecDeque};

/// Entries kept per pane.
pub const MAX_TASKS: usize = 32;
/// Sessions per pane; a report for one more only sets the overflow marker.
pub const MAX_SESSIONS: usize = 16;
/// Ended ids remembered per pane.
pub const MAX_TOMBSTONES: usize = 64;
/// Longer ids are refused (Claude's are ~17 characters).
pub const MAX_ID: usize = 128;
/// Labels are cut to this many characters (with "…").
pub const MAX_LABEL: usize = 80;
const MAX_KIND: usize = 16;
/// Not confirmed for a day: dropped (a lost `end` must not block a sleep forever).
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
    /// Hook time of the newest report that said it runs (start, or a snapshot listing it).
    at: i64,
}

#[derive(Debug, Default)]
pub struct Background {
    /// Oldest start first.
    tasks: Vec<Entry>,
    /// (session, id, when it ended).
    tombstones: VecDeque<(String, String, i64)>,
    /// Per session: the newest snapshot or clear applied.
    /// Per session: (the newest snapshot or clear applied, the newest clear).
    last_set: HashMap<String, (i64, i64)>,
    /// More work than listed, as of this hook time.
    overflow: Option<(i64, String)>,
}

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

fn clean(t: BackgroundTask, at: i64) -> Option<BackgroundTask> {
    Some(BackgroundTask {
        id: clean_id(&t.id)?,
        kind: clean_kind(&t.kind),
        label: clean_label(&t.label),
        since_ms: at,
    })
}

impl Background {
    /// Applies `session`'s report made at hook time `at` (orchd's clock `now` for expiry);
    /// true when what clients see changed.
    pub fn apply(&mut self, session: &str, op: BackgroundOp, at: i64, now: i64) -> bool {
        let before = self.state(now);
        let session = clean_id(session).unwrap_or_default();
        let empty = match &op {
            BackgroundOp::Clear {} => true,
            BackgroundOp::Set { tasks, .. } => tasks.is_empty(),
            _ => false,
        };
        let snapshot = matches!(op, BackgroundOp::Set { .. } | BackgroundOp::Clear {});
        if !self.admit(&session) {
            // No room for this session: an empty report says nothing runs, so it marks nothing.
            if !empty {
                self.overflowed(at, &session);
            }
        } else {
            let last = self.last_set.get(&session).copied();
            match op {
                BackgroundOp::Start { task } => {
                    // Older than the session's last clear (e.g. its SessionEnd): over already.
                    if last.is_none_or(|(_, clear)| at >= clear) {
                        self.start(&session, task, at)
                    }
                }
                BackgroundOp::End { id } => self.end(&session, &id, at),
                BackgroundOp::Set { tasks, ended } => {
                    if let Some(id) = ended {
                        self.end(&session, &id, at);
                    }
                    if last.is_none_or(|(t, _)| t <= at) {
                        let clear = last.map_or(i64::MIN, |l| l.1);
                        self.last_set.insert(session.clone(), (at, clear));
                        // Same time as the newest applied: merged, nothing removed.
                        let union = last.is_some_and(|(t, _)| t == at);
                        self.set(&session, tasks, at, union);
                    }
                }
                BackgroundOp::Clear {} => {
                    let (t, c) = last.unwrap_or((at, at));
                    self.last_set
                        .insert(session.clone(), (t.max(at), c.max(at)));
                    self.tasks.retain(|e| e.session != session || e.at >= at);
                    self.tombstones
                        .retain(|(s, _, t)| *s != session || *t >= at);
                }
            }
        }
        // Only a newer snapshot of the session that overflowed, leaving nothing listed, says
        // its unlisted work is over.
        if snapshot
            && self.tasks.is_empty()
            && self
                .overflow
                .as_ref()
                .is_some_and(|(o, s)| *s == session && at > *o)
        {
            self.overflow = None;
        }
        self.state(now) != before
    }

    /// Room for `session`: known, or fewer than [`MAX_SESSIONS`] with entries. Remembered
    /// snapshot times of sessions without entries make room (oldest first).
    fn admit(&mut self, session: &str) -> bool {
        if self.last_set.contains_key(session) || self.tasks.iter().any(|e| e.session == session) {
            return true;
        }
        let mut busy: Vec<&str> = self.tasks.iter().map(|e| e.session.as_str()).collect();
        busy.sort_unstable();
        busy.dedup();
        if busy.len() >= MAX_SESSIONS {
            return false;
        }
        while self.last_set.len() >= MAX_SESSIONS {
            let idle = self
                .last_set
                .iter()
                .filter(|(s, _)| !self.tasks.iter().any(|e| e.session == **s))
                .min_by_key(|(_, t)| t.0)
                .map(|(s, _)| s.clone());
            match idle {
                Some(s) => self.last_set.remove(&s),
                None => break,
            };
        }
        true
    }

    /// Marks the pane, as of the newest such report and its session.
    fn overflowed(&mut self, at: i64, session: &str) {
        if self.overflow.as_ref().is_none_or(|(o, _)| at >= *o) {
            self.overflow = Some((at, session.into()));
        }
    }

    fn start(&mut self, session: &str, task: BackgroundTask, at: i64) {
        let Some(t) = clean(task, at) else { return };
        let tomb = self
            .tombstones
            .iter()
            .position(|(s, i, _)| s == session && *i == t.id);
        match tomb {
            Some(i) if self.tombstones[i].2 > at => return, // ended after this start
            Some(i) => {
                self.tombstones.remove(i);
            }
            None => {}
        }
        self.add(session, t, at);
    }

    fn end(&mut self, session: &str, id: &str, at: i64) {
        let Some(id) = clean_id(id) else { return };
        // Ends what started before it; a run that started at or after it is a newer run, kept,
        // and then the id is not tombstoned either.
        let same = |e: &Entry| e.session == session && e.task.id == id;
        if self.tasks.iter().any(|e| same(e) && e.task.since_ms >= at) {
            return;
        }
        self.tasks.retain(|e| !same(e));
        match self
            .tombstones
            .iter_mut()
            .find(|(s, i, _)| s == session && *i == id)
        {
            Some(t) => t.2 = t.2.max(at),
            None => {
                if self.tombstones.len() >= MAX_TOMBSTONES {
                    self.tombstones.pop_front();
                }
                self.tombstones.push_back((session.into(), id, at));
            }
        }
    }

    /// Adds or confirms one entry.
    fn add(&mut self, session: &str, t: BackgroundTask, at: i64) {
        let full = self.tasks.len() >= MAX_TASKS;
        match self
            .tasks
            .iter_mut()
            .find(|e| e.session == session && e.task.id == t.id)
        {
            Some(e) => {
                e.task.kind = t.kind;
                e.task.label = t.label;
                e.at = e.at.max(at);
            }
            None if full => self.overflowed(at, session),
            None => {
                self.tasks.push(Entry {
                    session: session.into(),
                    task: t,
                    at,
                });
                self.tasks.sort_by_key(|e| e.task.since_ms);
            }
        }
    }

    /// A snapshot: what it lists runs (an ended id excepted); what it does not list ended,
    /// unless its own report is as new as the snapshot or newer, or `union` (a tie).
    fn set(&mut self, session: &str, tasks: Vec<BackgroundTask>, at: i64, union: bool) {
        let listed: Vec<BackgroundTask> = tasks
            .into_iter()
            .filter_map(|t| clean(t, at))
            .filter(|t| {
                !self
                    .tombstones
                    .iter()
                    .any(|(s, i, _)| s == session && *i == t.id)
            })
            .collect();
        self.tasks.retain(|e| {
            union || e.session != session || e.at >= at || listed.iter().any(|t| t.id == e.task.id)
        });
        for t in listed {
            self.add(session, t, at);
        }
    }

    fn expire(&mut self, now: i64) {
        self.tasks.retain(|e| now - e.at < MAX_AGE_MS);
        self.last_set.retain(|_, t| now - t.0 < MAX_AGE_MS);
        if self
            .overflow
            .as_ref()
            .is_some_and(|(o, _)| now - o >= MAX_AGE_MS)
        {
            self.overflow = None;
        }
    }

    /// What runs now (oldest first) and whether more runs than is listed.
    pub fn state(&mut self, now: i64) -> (Vec<BackgroundTask>, bool) {
        self.expire(now);
        let tasks = self.tasks.iter().map(|e| e.task.clone()).collect();
        (tasks, self.overflow.is_some())
    }

    /// Forgets everything (the pane's program ended).
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// "2 background tasks running (subagent Explore, shell `npm test` for 3 min)", or with
/// `overflow` "more background work running than orchd lists (…)".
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

    fn set(ids: &[(&str, &str)], ended: Option<&str>) -> BackgroundOp {
        BackgroundOp::Set {
            tasks: ids.iter().map(|(i, k)| task(i, k, "x")).collect(),
            ended: ended.map(String::from),
        }
    }

    fn end(id: &str) -> BackgroundOp {
        BackgroundOp::End { id: id.into() }
    }

    fn ids(b: &mut Background) -> Vec<String> {
        b.state(T).0.into_iter().map(|t| t.id).collect()
    }

    const S: &str = "outer";
    /// orchd's clock in these tests (expiry), after every report time used.
    const T: i64 = 1_000_000;

    #[test]
    fn set_start_end_clear() {
        let mut b = Background::default();
        let explore = || BackgroundOp::Start {
            task: task("a1", "subagent", "Explore"),
        };
        assert!(b.apply(S, explore(), 1000, T));
        assert!(!b.apply(S, explore(), 5000, T), "nothing new to show");
        b.apply(
            S,
            set(&[("s1", "shell"), ("a1", "subagent")], None),
            7000,
            T,
        );
        let now = b.state(T).0;
        assert_eq!(
            now.iter()
                .map(|t| (t.id.as_str(), t.since_ms))
                .collect::<Vec<_>>(),
            [("a1", 1000), ("s1", 7000)],
            "since stays the start"
        );
        assert!(b.apply(S, end("a1"), 8000, T));
        assert!(!b.apply(S, end("nope"), 8000, T));
        assert_eq!(ids(&mut b), ["s1"]);
        assert!(b.apply(S, set(&[], None), 9000, T));
        assert!(ids(&mut b).is_empty());
        b.apply(S, start("x", ""), 9500, T);
        assert_eq!(b.state(T).0[0].kind, "other");
        assert!(b.apply(S, BackgroundOp::Clear {}, 9600, T));
        assert!(ids(&mut b).is_empty());
    }

    /// Rule 1: SubagentStop's one report ends the subagent and shows the shell its snapshot
    /// reveals in the same step: there is no moment with neither listed.
    #[test]
    fn a_subagent_stop_ends_it_and_reveals_the_shell_in_one_step() {
        let mut b = Background::default();
        b.apply(S, start("sub", "subagent"), 100, T);
        b.apply(
            S,
            set(&[("sub", "subagent"), ("sh", "shell")], Some("sub")),
            200,
            T,
        );
        assert_eq!(ids(&mut b), ["sh"]);
    }

    /// Two siblings stop at once and each snapshot lists the other: neither comes back, in
    /// either order of arrival.
    #[test]
    fn ended_ids_are_not_brought_back_by_a_snapshot() {
        for order in [[0, 1], [1, 0]] {
            let mut b = Background::default();
            b.apply(S, start("a", "subagent"), 100, T);
            b.apply(S, start("b", "subagent"), 100, T);
            let reports = [
                set(&[("a", "subagent"), ("b", "subagent")], Some("a")),
                set(&[("a", "subagent"), ("b", "subagent")], Some("b")),
            ];
            for i in order {
                b.apply(S, reports[i].clone(), 200 + i as i64, T);
            }
            assert!(ids(&mut b).is_empty(), "{order:?}");
        }
        // A start older than the end does not reopen it, a newer one does.
        let mut b = Background::default();
        b.apply(S, end("a"), 500, T);
        b.apply(S, start("a", "subagent"), 400, T);
        assert!(ids(&mut b).is_empty());
        b.apply(S, start("a", "subagent"), 600, T);
        assert_eq!(ids(&mut b), ["a"]);
        // Another session's same id is its own.
        b.apply("other", set(&[("a", "subagent")], None), 700, T);
        assert_eq!(ids(&mut b).len(), 2);
    }

    /// Rule 2: two snapshots of one session applied in reverse order keep the newer one's
    /// shell; a snapshot never removes an entry confirmed after it.
    #[test]
    fn newer_information_wins() {
        let mut b = Background::default();
        b.apply(S, set(&[("sh", "shell")], None), 200, T);
        b.apply(S, set(&[], None), 100, T);
        assert_eq!(ids(&mut b), ["sh"], "the older snapshot is ignored");
        // A start newer than a snapshot survives it (that snapshot was taken before).
        b.apply(S, start("new", "subagent"), 400, T);
        b.apply(S, set(&[("sh", "shell")], None), 300, T);
        assert_eq!(ids(&mut b), ["sh", "new"]);
        // Even past the newest snapshot: a confirmation newer than a later set keeps it.
        b.apply(S, set(&[("sh", "shell")], None), 350, T);
        assert_eq!(ids(&mut b), ["sh", "new"]);
        // An older set's ended id still ends (a fact about that subagent); its snapshot is
        // ignored.
        b.apply(S, start("y", "subagent"), 320, T);
        b.apply(S, set(&[], Some("y")), 330, T);
        assert_eq!(ids(&mut b), ["sh", "new"]);
        // A clear removes only what is not newer than it.
        b.apply(S, start("late", "shell"), 900, T);
        b.apply(S, BackgroundOp::Clear {}, 800, T);
        assert_eq!(ids(&mut b), ["late"]);
        // A set older than that clear changes nothing.
        b.apply(S, set(&[("zombie", "shell")], None), 700, T);
        assert_eq!(ids(&mut b), ["late"]);
    }

    /// A nested session (a `claude -p` run inside the pane) touches only its own entries.
    #[test]
    fn sessions_own_their_entries() {
        let mut b = Background::default();
        b.apply(S, start("outer-sub", "subagent"), 100, T);
        b.apply("nested", start("n1", "shell"), 100, T);
        b.apply("nested", set(&[], None), 200, T);
        b.apply("nested", end("outer-sub"), 200, T);
        b.apply("nested", BackgroundOp::Clear {}, 300, T);
        assert_eq!(ids(&mut b), ["outer-sub"]);
        b.apply("", start("anon", "shell"), 300, T);
        b.apply(S, BackgroundOp::Clear {}, 400, T);
        assert_eq!(ids(&mut b), ["anon"], "no session id: its own bucket");
    }

    #[test]
    fn expiry_counts_from_the_last_confirmation() {
        let mut b = Background::default();
        b.apply(S, start("old", "shell"), 0, 0);
        b.apply(S, start("new", "shell"), MAX_AGE_MS / 2, 0);
        assert_eq!(b.state(MAX_AGE_MS - 1).0.len(), 2);
        assert_eq!(b.state(MAX_AGE_MS).0.len(), 1);
        b.apply(S, set(&[("new", "shell")], None), MAX_AGE_MS, MAX_AGE_MS);
        let t = b.state(MAX_AGE_MS + MAX_AGE_MS / 2).0[0].clone();
        assert_eq!(t.since_ms, MAX_AGE_MS / 2, "since stays the start");
        assert!(b.state(2 * MAX_AGE_MS).0.is_empty());
    }

    /// Rule 3 for bounds: what does not fit marks the pane; only a newer snapshot leaving
    /// nothing listed clears that.
    #[test]
    fn overflow_is_cleared_only_by_newer_emptiness() {
        let many: Vec<String> = (0..MAX_TASKS).map(|i| format!("c{i}")).collect();
        let many: Vec<(&str, &str)> = many.iter().map(|i| (i.as_str(), "subagent")).collect();
        let mut b = Background::default();
        b.apply(S, set(&many, None), 100, T);
        b.apply(S, start("c33", "subagent"), 200, T);
        assert!(b.state(T).1, "child 33 did not fit");
        // An older 32-entry snapshot after child 33's start does not clear the marker.
        b.apply(S, set(&many, None), 150, T);
        assert!(b.state(T).1);
        // The listed ones end one by one: still marked (child 33 may run).
        for (id, _) in &many {
            b.apply(S, end(id), 300, T);
        }
        assert!(b.state(T).0.is_empty());
        assert!(b.state(T).1);
        // An empty snapshot older than the marker does not clear it, a newer one does.
        b.apply(S, set(&[], None), 190, T);
        assert!(b.state(T).1);
        b.apply(S, set(&[], None), 400, T);
        assert!(!b.state(T).1);
        // Expires after a day (the ended ids above stay ended: a fresh pane state here).
        let mut b = Background::default();
        b.apply(S, set(&many, None), 500, T);
        b.apply(S, start("more", "shell"), 600, T);
        assert!(b.state(600 + MAX_AGE_MS - 1).1);
        assert!(!b.state(600 + MAX_AGE_MS).1);
    }

    /// Fix 1: Only the session that overflowed clears the marker: A fills the pane, B's child does
    /// not fit, A's empty Stop leaves nothing listed but B's child may run.
    #[test]
    fn overflow_belongs_to_the_session_that_caused_it() {
        let many: Vec<String> = (0..MAX_TASKS).map(|i| format!("c{i}")).collect();
        let many: Vec<(&str, &str)> = many.iter().map(|i| (i.as_str(), "subagent")).collect();
        let mut b = Background::default();
        b.apply("A", set(&many, None), 100, T);
        b.apply("B", start("b1", "subagent"), 200, T);
        assert!(b.state(T).1);
        b.apply("A", set(&[], None), 300, T);
        b.apply("A", BackgroundOp::Clear {}, 400, T);
        assert!(b.state(T).0.is_empty());
        assert!(b.state(T).1, "A's emptiness says nothing about B");
        b.apply("B", set(&[], None), 500, T);
        assert!(!b.state(T).1);
    }

    /// Fix 2: Ties keep: an empty snapshot stamped in the same millisecond as the one listing a
    /// shell does not drop it, in either order; a set drops only what is strictly older.
    #[test]
    fn ties_keep_never_drop() {
        for first_empty in [false, true] {
            let mut b = Background::default();
            let (shell, empty) = (set(&[("sh", "shell")], None), set(&[], None));
            let (x, y) = if first_empty {
                (empty, shell)
            } else {
                (shell, empty)
            };
            b.apply(S, x, 100, T);
            b.apply(S, y, 100, T);
            assert_eq!(ids(&mut b), ["sh"], "first_empty {first_empty}");
        }
        let mut b = Background::default();
        b.apply(S, start("sub", "subagent"), 100, T);
        b.apply(S, set(&[], None), 100, T);
        b.apply(S, BackgroundOp::Clear {}, 100, T);
        assert_eq!(ids(&mut b), ["sub"], "a start at the same time is kept");
    }

    /// Fix 3: A delayed end older than a restart of the same id leaves the new run, and does not
    /// tombstone it: the next snapshot confirming it keeps it.
    #[test]
    fn an_older_end_does_not_tombstone_a_newer_run() {
        let mut b = Background::default();
        b.apply(S, start("c", "subagent"), 300, T);
        b.apply(S, end("c"), 200, T);
        b.apply(S, set(&[("other", "shell")], Some("c")), 250, T);
        assert_eq!(ids(&mut b), ["other", "c"]);
        b.apply(S, set(&[("c", "subagent")], None), 400, T);
        assert_eq!(ids(&mut b), ["c"]);
    }

    /// Fix 4: A delayed start from before the session's end (SessionEnd = clear) is no phantom.
    #[test]
    fn a_start_older_than_the_last_clear_is_ignored() {
        let mut b = Background::default();
        b.apply(S, end("c"), 200, T);
        b.apply(S, BackgroundOp::Clear {}, 300, T);
        b.apply(S, start("c", "subagent"), 100, T);
        b.apply(S, start("d", "subagent"), 250, T);
        assert!(ids(&mut b).is_empty());
        b.apply(S, start("e", "subagent"), 300, T);
        assert_eq!(ids(&mut b), ["e"], "not older: kept");
    }

    /// Fix 5: A session without room that reports nothing running does not mark the pane.
    #[test]
    fn an_empty_report_never_overflows() {
        let mut b = Background::default();
        for i in 0..MAX_SESSIONS {
            b.apply(&format!("s{i}"), start("t", "shell"), 100, T);
        }
        b.apply("late", BackgroundOp::Clear {}, 200, T);
        b.apply("late", set(&[], Some("x")), 200, T);
        assert!(!b.state(T).1);
        b.apply("late", set(&[("y", "shell")], None), 200, T);
        assert!(b.state(T).1, "one that runs something does");
    }

    /// 40 sessions: nothing grows past its bound; the ones that do not fit only mark.
    #[test]
    fn many_sessions_stay_bounded() {
        let mut b = Background::default();
        for i in 0..40 {
            let s = format!("s{i}");
            b.apply(&s, start(&format!("t{i}"), "shell"), i, T);
            b.apply(&s, end(&format!("gone{i}")), i, T);
            b.apply(&s, set(&[(&format!("t{i}"), "shell")], None), i, T);
        }
        assert_eq!(b.tasks.len(), MAX_SESSIONS);
        assert!(b.last_set.len() <= MAX_SESSIONS);
        assert!(b.tombstones.len() <= MAX_TOMBSTONES);
        assert!(b.state(T).1);
        // Ended sessions make room for new ones.
        for i in 0..MAX_SESSIONS {
            b.apply(&format!("s{i}"), BackgroundOp::Clear {}, 1000, T);
        }
        b.apply("fresh", start("f", "shell"), 1001, T);
        assert!(ids(&mut b).contains(&"f".to_string()));
        assert!(b.last_set.len() <= MAX_SESSIONS);
    }

    #[test]
    fn ids_and_text_are_clean() {
        let mut b = Background::default();
        for bad in ["", "   ", "a\u{1b}b", &"x".repeat(MAX_ID + 1)] {
            assert!(!b.apply(S, start(bad, "shell"), 0, T));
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
            T,
        );
        let t = &b.state(T).0[0];
        assert_eq!(t.kind, "subagent");
        assert_eq!(t.label, "npm test [31m--watch");
        assert_eq!(clean_label(&"y".repeat(500)).chars().count(), MAX_LABEL);
        assert!(clean_label(&"y".repeat(500)).ends_with('…'));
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
