//! Background work per pane (`pane.background`), end to end: a fake Claude in a pane runs the
//! real `orch hook` with real Claude Code payloads (crates/orch/tests/fixtures/claude-hooks),
//! so the report comes from the pane's own process tree as it does with Claude.

use orch_proto::api::{Request, SendPane, Spawn, Stream, UiOp};
use orch_proto::client::{ClientError, Conn};
use serde_json::Value;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::Duration;

struct D {
    child: Child,
    socket: PathBuf,
    dir: PathBuf,
}

impl Drop for D {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn daemon(tag: &str) -> D {
    daemon_with(tag, "").await
}

/// With failure injection (`ORCHD_FAULT`), to hold a sleep at a point.
async fn daemon_with(tag: &str, fault: &str) -> D {
    let dir = std::env::temp_dir().join(format!(
        "orch-bg-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(dir.join("home")).unwrap();
    let socket = dir.join("s.sock");
    let child = Command::new(env!("CARGO_BIN_EXE_orchd"))
        .arg("--socket")
        .arg(&socket)
        .arg("--db")
        .arg(dir.join("db"))
        .env("HOME", dir.join("home"))
        .env_remove("ORCH_HOST")
        .env_remove("ORCH_PANE")
        .env_remove("ORCH_AGENT")
        .env("ORCHD_AUTOSAVE_DEBOUNCE_MS", "100")
        .env("ORCHD_AUTOSAVE_INTERVAL_MS", "200")
        .env("ORCHD_FAULT", fault)
        .spawn()
        .unwrap();
    let d = D { child, socket, dir };
    conn(&d).await;
    d
}

async fn conn(d: &D) -> Conn {
    for _ in 0..200 {
        if let Ok(mut c) = Conn::unix(&d.socket).await {
            if c.request(&Request::Ping {}).await.is_ok() {
                return c;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("private daemon did not start");
}

async fn req(d: &D, r: Request) -> Result<Value, ClientError> {
    conn(d).await.request(&r).await
}

fn orch() -> PathBuf {
    Path::new(env!("CARGO_BIN_EXE_orchd")).with_file_name("orch")
}

fn orch_cli(d: &D, args: &[&str]) -> std::process::Output {
    Command::new(orch())
        .arg("--socket")
        .arg(&d.socket)
        .args(args)
        .env("HOME", d.dir.join("home"))
        .env_remove("ORCH_HOST")
        .env_remove("ORCH_PANE")
        .output()
        .unwrap()
}

fn fixture(name: &str) -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../orch/tests/fixtures/claude-hooks")
        .join(format!("{name}.json"));
    assert!(p.is_file(), "{}", p.display());
    p.canonicalize().unwrap().to_string_lossy().into_owned()
}

/// A fake Claude: an idle screen; every line typed into it is a hook payload file, which it
/// hands to `orch hook` (a child, as Claude runs its hooks); "quit" ends it.
fn fake(d: &D) -> String {
    let program = d.dir.join("agent").join("claude");
    std::fs::create_dir_all(program.parent().unwrap()).unwrap();
    let script = format!(
        r#"#!/bin/sh
stty -echo
printf 'Done\n⏵⏵ auto mode on (shift+tab to cycle)\n'
while IFS= read -r line; do
    [ "$line" = quit ] && exit 0
    case "$line" in
    "later "*)
        # later <seconds> <file>: the hook runs in the background after a while.
        set -- $line
        (sleep "$2"; '{orch}' --socket '{sock}' hook < "$3" >> '{dir}/hook-out' 2>&1
         echo "$3" >> '{dir}/handled-later') &
        ;;
    *)
        '{orch}' --socket '{sock}' hook < "$line" >> '{dir}/hook-out' 2>&1
        echo "$line" >> '{dir}/handled'
        ;;
    esac
done
"#,
        orch = orch().display(),
        sock = d.socket.display(),
        dir = program.parent().unwrap().display(),
    );
    std::fs::write(&program, script).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    program.to_string_lossy().into_owned()
}

/// Has the fake run the hook with `fixture` and wait until it did.
async fn hook(d: &D, pane: &str, name: &str) {
    let path = fixture(name);
    let handled = d.dir.join("agent").join("handled");
    let before = std::fs::read_to_string(&handled).unwrap_or_default().len();
    req(
        d,
        Request::Send(SendPane {
            pane: pane.into(),
            text: path,
            enter: true,
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    for _ in 0..400 {
        if std::fs::read_to_string(&handled).unwrap_or_default().len() > before {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the fake never ran the hook with {name}");
}

async fn pane_row(d: &D, pane: &str) -> Value {
    let v = req(d, Request::ListPanes {}).await.unwrap();
    v["panes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == pane)
        .cloned()
        .unwrap()
}

async fn wait_status(d: &D, pane: &str, status: &str) {
    for _ in 0..400 {
        if pane_row(d, pane).await["agent_status"] == status {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("{pane} never became {status}");
}

async fn labels(d: &D, pane: &str) -> Vec<String> {
    pane_row(d, pane).await["background"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            format!(
                "{} {}",
                t["kind"].as_str().unwrap(),
                t["label"].as_str().unwrap()
            )
        })
        .collect()
}

async fn blockers(d: &D, ws: &str) -> Vec<String> {
    let v = req(
        d,
        Request::Ui(UiOp::SleepWorkspace {
            workspace: ws.into(),
            force: false,
            dry_run: true,
        }),
    )
    .await
    .unwrap();
    serde_json::from_value(v["plan"]["blockers"].clone()).unwrap()
}

/// A workspace "bg" holding the fake Claude; (workspace id, pane).
async fn agent_ws(d: &D) -> (String, String) {
    let v = req(
        d,
        Request::Ui(UiOp::NewWorkspace {
            label: Some("bg".into()),
            spawn: Spawn {
                argv: vec![fake(d)],
                cwd: Some(d.dir.join("agent").to_string_lossy().into_owned()),
                rows: Some(20),
                cols: Some(100),
                ..Default::default()
            },
        }),
    )
    .await
    .unwrap();
    let ws = v["session"]["workspaces"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let pane = v["pane"]["id"].as_str().unwrap().to_string();
    wait_status(d, &pane, "idle").await;
    (ws, pane)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reported_background_work_shows_and_blocks_a_sleep_until_it_ends() {
    let d = daemon("show").await;
    let (ws, pane) = agent_ws(&d).await;
    assert!(labels(&d, &pane).await.is_empty());
    assert!(blockers(&d, &ws).await.is_empty());

    // The event stream announces it.
    let (mut events, mut w) = conn(&d).await.into_parts();
    w.send_body("ev", serde_json::to_value(Request::Subscribe {}).unwrap())
        .await
        .unwrap();
    hook(&d, &pane, "subagent-start").await;
    assert_eq!(labels(&d, &pane).await, ["subagent Explore"]);
    let (mut panes_seen, mut agents_seen) = (false, false);
    let _ = tokio::time::timeout(Duration::from_secs(10), async {
        while let Ok(Some(f)) = events.next().await {
            if let Ok(Stream::Event { event }) = serde_json::from_value::<Stream>(f.body) {
                match *event {
                    orch_proto::api::Event::Panes { panes } => {
                        panes_seen |= panes
                            .iter()
                            .any(|p| p.id == pane && p.background.len() == 1)
                    }
                    orch_proto::api::Event::Agents { agents } => {
                        agents_seen |= agents.iter().any(|a| {
                            a.pane.as_deref() == Some(&format!("orch:{pane}"))
                                && a.background.len() == 1
                        })
                    }
                    _ => {}
                }
            }
            if panes_seen && agents_seen {
                return;
            }
        }
    })
    .await;
    assert!(panes_seen && agents_seen, "panes and agent rows announced");
    // Still idle: it can take input; the work is its own fact.
    assert_eq!(pane_row(&d, &pane).await["agent_status"], "idle");

    // SubagentStop: that one ended; its snapshot (still listing it) brings the shell.
    hook(&d, &pane, "subagent-stop").await;
    assert_eq!(labels(&d, &pane).await, ["shell sleep 20"]);
    // The hook printed nothing for Claude to read (no bus messages waiting).
    let out = std::fs::read_to_string(d.dir.join("agent/hook-out")).unwrap_or_default();
    assert_eq!(out, "", "the hook stays silent");

    // `orch agents`, `orch ls`, `orch watch` show it.
    let agents = orch_cli(&d, &["agents"]);
    let text = String::from_utf8_lossy(&agents.stdout);
    // (No Stop hook ran yet, so the bus status is still "unknown".)
    assert!(text.contains("unknown +1"), "{text}");
    assert!(text.contains("background: shell `sleep 20`"), "{text}");
    let ls = String::from_utf8_lossy(&orch_cli(&d, &["ls"]).stdout).into_owned();
    assert!(ls.contains("background: shell `sleep 20`"), "{ls}");
    let watch = orch_cli(&d, &["watch", "--once"]);
    let line: Value = serde_json::from_slice(&watch.stdout).unwrap();
    let agent = line["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["pane"] == format!("orch:{pane}"))
        .unwrap()
        .clone();
    assert_eq!(agent["status"], "idle");
    assert_eq!(agent["background"][0]["id"], "bcs4mxp8s");
    assert_eq!(agent["background"][0]["kind"], "shell");
    assert_eq!(agent["background_overflow"], false);
    assert_eq!(line["workspaces"][0]["background"], 1);

    // A sleep is refused, naming the work: exit 15 with the reason.
    let b = blockers(&d, &ws).await.join("\n");
    assert!(
        b.contains("has 1 background task running (shell `sleep 20`)")
            && b.contains("they end and are not resumed"),
        "{b}"
    );
    let out = orch_cli(&d, &["ws", "sleep", "bg"]);
    assert_eq!(out.status.code(), Some(15));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("background task running"), "{err}");

    // The next snapshot says it is over: no blocker.
    hook(&d, &pane, "stop-nothing-left").await;
    assert!(labels(&d, &pane).await.is_empty());
    assert!(blockers(&d, &ws).await.is_empty());

    // Two sessions in one pane (a nested `claude -p` under the same ORCH_PANE): each one's
    // reports touch only its own work.
    hook(&d, &pane, "stop-subagent-running").await; // session 2
    hook(&d, &pane, "subagent-start").await; // session 1
    assert_eq!(
        labels(&d, &pane).await,
        ["subagent general-purpose", "subagent Explore"]
    );
    hook(&d, &pane, "session-end").await; // session 1 ends
    assert_eq!(labels(&d, &pane).await, ["subagent general-purpose"]);
    hook(&d, &pane, "subagent-stop-after-stop").await; // session 2's subagent ends
    assert!(labels(&d, &pane).await.is_empty());

    // A tool call inside a subagent leaves the idle agent idle; the main agent's own makes it
    // working (as before).
    let status = |d: &D| {
        let out = orch_cli(d, &["agents", "--json"]);
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        v["agents"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|a| a["pane"] == format!("orch:{pane}"))
            .map(|a| a["status"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    hook(&d, &pane, "pre-tool-use-in-subagent").await;
    assert!(
        !status(&d).contains(&"working".to_string()),
        "{:?}",
        status(&d)
    );
    hook(&d, &pane, "pre-tool-use-background-shell").await;
    assert!(status(&d).contains(&"working".to_string()));
}

/// The pane's background work and sleep never race: a report accepted while the workspace
/// was inspected refuses the (unforced) sleep; one after the commit is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_report_during_a_sleep_is_never_lost() {
    let d = daemon_with("race", "sleep_inspected_ms=2000,sleep_before_kill_ms=2500").await;
    let (_ws, pane) = agent_ws(&d).await;
    let later = d.dir.join("agent/handled-later");
    let type_line = |text: String| {
        req(
            &d,
            Request::Send(SendPane {
                pane: pane.clone(),
                text,
                enter: true,
                ..Default::default()
            }),
        )
    };
    // Reported while the plan is being made (after the inspection, before the commit).
    type_line(format!("later 0.8 {}", fixture("subagent-start")))
        .await
        .unwrap();
    let out = orch_cli(&d, &["ws", "sleep", "bg"]);
    assert_eq!(out.status.code(), Some(15));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("started while it was checked"), "{err}");
    assert!(std::fs::read_to_string(&later).is_ok_and(|t| t.contains("subagent-start")));
    assert_eq!(labels(&d, &pane).await, ["subagent Explore"]);
    // Not sealed after the refusal: reports go on.
    hook(&d, &pane, "subagent-stop").await;
    assert_eq!(labels(&d, &pane).await, ["shell sleep 20"]);
    hook(&d, &pane, "stop-nothing-left").await;
    assert!(labels(&d, &pane).await.is_empty());

    // Reported after the commit (while its programs are being ended): refused.
    type_line(format!("later 3.0 {}", fixture("stop-shell-running")))
        .await
        .unwrap();
    let sleeper = std::thread::spawn({
        let socket = d.socket.clone();
        let home = d.dir.join("home");
        move || {
            Command::new(orch())
                .arg("--socket")
                .arg(socket)
                .args(["ws", "sleep", "bg"])
                .env("HOME", home)
                .env_remove("ORCH_HOST")
                .env_remove("ORCH_PANE")
                .output()
                .unwrap()
        }
    });
    for _ in 0..400 {
        if std::fs::read_to_string(&later).is_ok_and(|t| t.contains("stop-shell-running")) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(std::fs::read_to_string(&later).is_ok_and(|t| t.contains("stop-shell-running")));
    assert!(
        labels(&d, &pane).await.is_empty(),
        "refused after the commit"
    );
    let out = sleeper.join().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Only the connecting process counts, not the pid a message claims; through `orch proxy`
/// (`--host`) the peer is the proxy, outside every pane.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claimed_pid_does_not_make_a_report_from_the_pane() {
    let d = daemon("spoof").await;
    let (_ws, pane) = agent_ws(&d).await;
    hook(&d, &pane, "subagent-start").await;
    let pid = pane_row(&d, &pane).await["pid"].as_u64().unwrap() as u32;
    let clear = Request::PaneBackground(orch_proto::api::PaneBackground {
        pane: pane.clone(),
        reporter_pid: pid,
        agent: "claude".into(),
        session: String::new(),
        op: orch_proto::api::BackgroundOp::Clear {},
    });
    let e = req(&d, clear.clone()).await.unwrap_err();
    assert!(e.to_string().contains("background_origin"), "{e}");
    let mut proxy = tokio::process::Command::new(orch())
        .arg("--socket")
        .arg(&d.socket)
        .arg("proxy")
        .env_remove("ORCH_HOST")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut c = Conn::from_parts(
        Box::new(proxy.stdout.take().unwrap()),
        Box::new(proxy.stdin.take().unwrap()),
    );
    assert!(
        c.request(&Request::Ping {}).await.is_ok(),
        "the proxy works"
    );
    let e = c.request(&clear).await.unwrap_err();
    assert!(e.to_string().contains("background_origin"), "{e}");
    assert_eq!(labels(&d, &pane).await, ["subagent Explore"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_sleeps_with_background_work_and_marks_the_agent_interrupted() {
    let d = daemon("force").await;
    let (ws, pane) = agent_ws(&d).await;
    hook(&d, &pane, "stop-shell-running").await;
    assert_eq!(labels(&d, &pane).await.len(), 1);
    let out = orch_cli(&d, &["ws", "sleep", "--force", "bg"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let s: orch_proto::layout::Session =
        serde_json::from_value(req(&d, Request::UiGet {}).await.unwrap()).unwrap();
    let x = s.sleeping.iter().find(|x| x.workspace.id == ws).unwrap();
    assert!(
        x.panes[&pane].interrupted,
        "the wake note is the interrupted one"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_work_goes_with_the_pane() {
    let d = daemon("exit").await;
    let (_ws, pane) = agent_ws(&d).await;
    hook(&d, &pane, "subagent-start").await;
    assert_eq!(labels(&d, &pane).await.len(), 1);
    // A report from outside the pane's process tree (this test) is refused.
    let e = req(
        &d,
        Request::PaneBackground(orch_proto::api::PaneBackground {
            pane: pane.clone(),
            reporter_pid: std::process::id(),
            agent: "claude".into(),
            session: String::new(),
            op: orch_proto::api::BackgroundOp::Clear {},
        }),
    )
    .await
    .unwrap_err();
    assert!(e.to_string().contains("background_origin"), "{e}");
    assert_eq!(labels(&d, &pane).await.len(), 1);
    // The program ends: so does what it reported.
    req(
        &d,
        Request::Send(SendPane {
            pane: pane.clone(),
            text: "quit".into(),
            enter: true,
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    for _ in 0..400 {
        let row = pane_row(&d, &pane).await;
        if row["state"] == "exited" {
            assert_eq!(row["background"], serde_json::json!([]));
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the pane never exited");
}
