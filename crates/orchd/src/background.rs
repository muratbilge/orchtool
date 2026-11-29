//! Background work per pane: the subagents, background shells, … an agent's hook reported as
//! running (`pane.background`). In memory only, on the `Pane`: it goes with the pane (exit,
//! sleep, wake, restart all make new panes). Bounded, so a hook can't grow orchd's memory,
//! and an entry that is never ended expires after [`MAX_AGE_MS`].

use orch_proto::api::{BackgroundOp, BackgroundTask};

/// Tasks kept per pane; a start beyond it drops the oldest.
pub const MAX_TASKS: usize = 32;
/// Longer ids are refused (Claude's are ~17 characters).
pub const MAX_ID: usize = 128;
/// Labels are cut to this many characters (with "…").
pub const MAX_LABEL: usize = 80;
const MAX_KIND: usize = 16;
/// An entry nobody ended or replaced is dropped after a day: a lost `end` must not block a
/// sleep forever.
pub const MAX_AGE_MS: i64 = 24 * 3600 * 1000;

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

#[derive(Debug, Default)]
pub struct Background {
    /// Oldest first.
    tasks: Vec<BackgroundTask>,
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

fn clean(t: BackgroundTask, since_ms: i64) -> Option<BackgroundTask> {
    Some(BackgroundTask {
        id: clean_id(&t.id)?,
        kind: clean_kind(&t.kind),
        label: clean_label(&t.label),
        since_ms,
    })
}

impl Background {
    /// Applies a report; true when the set changed.
    pub fn apply(&mut self, op: BackgroundOp, now: i64) -> bool {
        let before = self.tasks.clone();
        match op {
            BackgroundOp::Clear {} => self.tasks.clear(),
            BackgroundOp::End { id } => self.tasks.retain(|t| t.id != id.trim()),
            BackgroundOp::Start { task } => {
                if let Some(t) = clean(task, now) {
                    match self.tasks.iter_mut().find(|x| x.id == t.id) {
                        // Known: keep since when it started; the newer kind / label win.
                        Some(x) => {
                            x.kind = t.kind;
                            x.label = t.label;
                        }
                        None => {
                            if self.tasks.len() >= MAX_TASKS {
                                self.tasks.remove(0);
                            }
                            self.tasks.push(t);
                        }
                    }
                }
            }
            BackgroundOp::Set { tasks } => {
                let mut next: Vec<BackgroundTask> = Vec::new();
                for t in tasks {
                    let Some(mut t) = clean(t, now) else { continue };
                    if next.iter().any(|x| x.id == t.id) {
                        continue;
                    }
                    if let Some(old) = self.tasks.iter().find(|x| x.id == t.id) {
                        t.since_ms = old.since_ms;
                    }
                    next.push(t);
                }
                next.sort_by_key(|t| t.since_ms);
                let extra = next.len().saturating_sub(MAX_TASKS);
                next.drain(..extra);
                self.tasks = next;
            }
        }
        self.expire(now);
        self.tasks != before
    }

    fn expire(&mut self, now: i64) {
        self.tasks.retain(|t| now - t.since_ms < MAX_AGE_MS);
    }

    /// What runs now (expired entries dropped), oldest first.
    pub fn current(&mut self, now: i64) -> Vec<BackgroundTask> {
        self.expire(now);
        self.tasks.clone()
    }
}

/// "2 background tasks running (subagent Explore, shell `npm test` for 3 min)".
pub fn describe(tasks: &[BackgroundTask], now: i64) -> String {
    let what: Vec<String> = tasks.iter().map(|t| one(t, now)).collect();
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

    #[test]
    fn set_start_end_clear() {
        let mut b = Background::default();
        assert!(b.apply(
            BackgroundOp::Start {
                task: task("a1", "subagent", "Explore")
            },
            1000
        ));
        assert!(!b.apply(
            BackgroundOp::Start {
                task: task("a1", "subagent", "Explore")
            },
            5000
        ));
        assert_eq!(
            b.current(5000)[0].since_ms,
            1000,
            "a repeated start keeps since"
        );
        // A snapshot keeps the since of what it already knew, adds the rest.
        assert!(b.apply(
            BackgroundOp::Set {
                tasks: vec![
                    task("s1", "shell", "sleep 20"),
                    task("a1", "subagent", "Explore")
                ]
            },
            7000
        ));
        let now = b.current(7000);
        assert_eq!(
            now.iter()
                .map(|t| (t.id.as_str(), t.since_ms))
                .collect::<Vec<_>>(),
            [("a1", 1000), ("s1", 7000)]
        );
        assert!(b.apply(BackgroundOp::End { id: "a1".into() }, 8000));
        assert!(!b.apply(BackgroundOp::End { id: "nope".into() }, 8000));
        assert_eq!(b.current(8000).len(), 1);
        assert!(b.apply(BackgroundOp::Set { tasks: vec![] }, 9000));
        assert!(b.current(9000).is_empty());
        b.apply(
            BackgroundOp::Start {
                task: task("x", "", ""),
            },
            9000,
        );
        assert_eq!(b.current(9000)[0].kind, "other");
        assert!(b.apply(BackgroundOp::Clear {}, 9000));
        assert!(b.current(9000).is_empty());
    }

    #[test]
    fn entries_expire_after_a_day() {
        let mut b = Background::default();
        b.apply(
            BackgroundOp::Start {
                task: task("old", "shell", "sleep 1d"),
            },
            0,
        );
        b.apply(
            BackgroundOp::Start {
                task: task("new", "shell", "x"),
            },
            MAX_AGE_MS / 2,
        );
        assert_eq!(b.current(MAX_AGE_MS - 1).len(), 2);
        let left = b.current(MAX_AGE_MS);
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id, "new");
        // A snapshot that still lists it does not renew it.
        b.apply(
            BackgroundOp::Set {
                tasks: vec![task("new", "shell", "x")],
            },
            MAX_AGE_MS,
        );
        assert!(b.current(MAX_AGE_MS / 2 + MAX_AGE_MS).is_empty());
    }

    #[test]
    fn sizes_are_bounded_and_text_is_one_clean_line() {
        let mut b = Background::default();
        for i in 0..(MAX_TASKS + 10) {
            b.apply(
                BackgroundOp::Start {
                    task: task(&format!("t{i}"), "shell", "x"),
                },
                i as i64,
            );
        }
        let now = b.current(1000);
        assert_eq!(now.len(), MAX_TASKS);
        assert_eq!(now[0].id, "t10", "the oldest went");
        let many: Vec<_> = (0..100)
            .map(|i| task(&format!("s{i}"), "shell", "x"))
            .collect();
        b.apply(BackgroundOp::Set { tasks: many }, 2000);
        assert_eq!(b.current(2000).len(), MAX_TASKS);

        let mut b = Background::default();
        for bad in ["", "   ", "a\u{1b}b", &"x".repeat(MAX_ID + 1)] {
            assert!(!b.apply(
                BackgroundOp::Start {
                    task: task(bad, "shell", "x")
                },
                0
            ));
        }
        b.apply(
            BackgroundOp::Start {
                task: task(
                    "ok",
                    "Sub Agent!\u{7}",
                    "\n  npm\ttest \u{1b}[31m--watch\nsecond line",
                ),
            },
            0,
        );
        let t = &b.current(0)[0];
        assert_eq!(t.kind, "subagent");
        assert_eq!(t.label, "npm test [31m--watch");
        assert_eq!(clean_label(&"y".repeat(500)).chars().count(), MAX_LABEL);
        assert!(clean_label(&"y".repeat(500)).ends_with('…'));
    }

    #[test]
    fn description_names_each_task() {
        let tasks = vec![
            BackgroundTask {
                since_ms: 0,
                ..task("a", "subagent", "Explore")
            },
            BackgroundTask {
                since_ms: 0,
                ..task("b", "shell", "npm test")
            },
        ];
        assert_eq!(
            describe(&tasks, 3 * 60_000),
            "2 background tasks running (subagent Explore for 3 min, shell `npm test` for 3 min)"
        );
        assert_eq!(
            describe(&tasks[..1], 1000),
            "1 background task running (subagent Explore)"
        );
    }
}
