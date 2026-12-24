//! The lease over stdio: two servers for one niri instance, the stop flag, and what
//! `status` and the audit log say.

use std::time::{Duration, Instant};

use niri_ipc::Action;
use serde_json::{Value, json};

use crate::atspi;
use crate::client::{CLIENT, Server, WAIT, report, run, tool_error};
use crate::dms;
use crate::elements::{WINDOW, app_window, objects, workspace};
use crate::fixture::{Fixture, eventually, exited, kill, shared_mode};
use crate::guard::guardian;
use crate::niri::{Niri, window_on};
use crate::noctalia::{self, UNLOCKED};
use crate::session::NiriProcess;

#[tokio::test]
async fn one_server_holds_the_lease_and_the_other_is_told_who() {
    let fixture = Fixture::new("lease");
    let _niri = NiriProcess::unlocked(&fixture).await;
    let mut first = Server::start(&fixture).await;
    let mut second = Server::start(&fixture).await;
    let label = format!("{CLIENT}/{}", first.pid);

    let held = first.structured("acquire_desktop").await;
    assert_eq!(held["holder"]["label"], label.as_str());
    assert_eq!(held["holder"]["pid"], first.serving_pid().await);
    // Asking again while holding it is fine.
    assert_eq!(first.structured("acquire_desktop").await, held);

    let (name, detail) = tool_error(&second.call("acquire_desktop", json!({})).await);
    assert_eq!(name, "lease_held");
    assert!(detail.contains(&format!("({label})")), "{detail}");
    let seen = second.structured("status").await;
    assert_eq!(
        seen["lease"],
        json!({"held_by_me": false, "holder": held["holder"], "error": null})
    );
    assert_eq!(
        first.structured("status").await["lease"]["held_by_me"],
        true
    );

    assert_eq!(
        first
            .structured_with("release_desktop", json!({"restore_focus": false}))
            .await,
        json!({"released": true, "users_window": null})
    );
    assert_eq!(
        first
            .structured_with("release_desktop", json!({"restore_focus": false}))
            .await,
        json!({"released": false, "users_window": null})
    );
    let taken = second.structured("acquire_desktop").await;
    assert_eq!(
        taken["holder"]["label"],
        format!("{CLIENT}/{}", second.pid).as_str()
    );
    let tools: Vec<Value> = fixture
        .audit_lines()
        .into_iter()
        .filter(|line| line["tool"] != "status")
        .map(|line| json!([line["tool"], line["error"]]))
        .collect();
    assert_eq!(
        tools,
        [
            json!(["acquire_desktop", null]),
            json!(["acquire_desktop", null]),
            json!(["acquire_desktop", "lease_held"]),
            json!(["release_desktop", null]),
            json!(["release_desktop", null]),
            json!(["acquire_desktop", null]),
        ]
    );
}

#[tokio::test]
async fn a_server_that_exits_gives_the_lease_up() {
    let fixture = Fixture::new("lease-exit");
    let _niri = NiriProcess::unlocked(&fixture).await;
    let mut first = Server::start(&fixture).await;
    first.structured("acquire_desktop").await;
    let (status, _, _) = first.stop().await;
    assert!(status.success());
    let mut second = Server::start(&fixture).await;
    assert_eq!(
        second.structured("status").await["lease"]["holder"],
        Value::Null
    );
    second.structured("acquire_desktop").await;
}

#[tokio::test]
async fn the_stop_flag_takes_the_lease_back_and_refuses_it_until_resume() {
    let fixture = Fixture::new("lease-stop");
    let _niri = NiriProcess::unlocked(&fixture).await;
    let mut server = Server::start(&fixture).await;
    server.structured("acquire_desktop").await;
    assert!(run(&fixture, "stop").await.status.success());
    let mut released = false;
    for _ in 0..250 {
        if server.structured("status").await["lease"]["held_by_me"] == false {
            released = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(released, "the stop flag didn't take the lease back");
    let (name, _) = tool_error(&server.call("acquire_desktop", json!({})).await);
    assert_eq!(name, "stopped");
    assert!(run(&fixture, "resume").await.status.success());
    server.structured("acquire_desktop").await;
}

#[tokio::test]
async fn the_lease_is_refused_while_input_may_be_stuck() {
    let fixture = Fixture::new("lease-dirty");
    let mut server = Server::start(&fixture).await;
    std::fs::create_dir_all(fixture.path("run/niri-computer-use/niri.test")).unwrap();
    std::fs::write(
        fixture.path("run/niri-computer-use/niri.test/input-dirty"),
        "",
    )
    .unwrap();
    let (name, _) = tool_error(&server.call("acquire_desktop", json!({})).await);
    assert_eq!(name, "recovery_required");
}

#[tokio::test]
async fn an_invalid_policy_file_makes_the_server_read_only() {
    let fixture = Fixture::new("lease-policy");
    let _niri = Niri::start(&fixture);
    std::fs::create_dir_all(fixture.path("config/niri-computer-use")).unwrap();
    std::fs::write(
        fixture.path("config/niri-computer-use/policy.toml"),
        "[[preset]]\nname = \"shell\"\nargv = [\"bash\"]\napp_id = \"x\"\n",
    )
    .unwrap();
    let mut server = Server::start(&fixture).await;
    let policy = &server.structured("status").await["policy"];
    assert_eq!(policy["state"], "invalid");
    assert!(policy["error"].as_str().unwrap().contains("starts bash"));
    let (name, detail) = tool_error(&server.call("acquire_desktop", json!({})).await);
    assert_eq!(name, "read_only");
    assert!(detail.contains("policy file is invalid"), "{detail}");
}

#[tokio::test]
async fn a_locked_screen_refuses_the_lease() {
    let fixture = Fixture::new("lease-locked");
    fixture.program("loginctl", "echo yes");
    let _niri = NiriProcess::start(&fixture, Some("c4")).await;
    let mut server = Server::start(&fixture).await;
    let (name, _) = tool_error(&server.call("acquire_desktop", json!({})).await);
    assert_eq!(name, "screen_locked");
    fixture.program("loginctl", "echo no");
    server.structured("acquire_desktop").await;
}

#[tokio::test]
async fn an_unknown_lock_state_refuses_the_lease() {
    let fixture = Fixture::new("lease-unknown");
    fixture.program("loginctl", "echo 'Failed to get session' >&2; exit 1");
    let _niri = NiriProcess::start(&fixture, Some("c4")).await;
    let mut server = Server::start(&fixture).await;
    assert_eq!(
        server.structured("status").await["lock"]["state"],
        "unknown"
    );
    let (name, detail) = tool_error(&server.call("acquire_desktop", json!({})).await);
    assert_eq!(name, "screen_locked");
    assert!(detail.contains("unknown"), "{detail}");
}

/// Makes `niri` focus the window a `FocusWindow` names, and say so.
fn moves_focus(niri: &Niri) {
    niri.effects(|action| {
        let Action::FocusWindow { id } = action else {
            return Vec::new();
        };
        vec![json!({"WindowFocusChanged": {"id": id}})]
    });
}

/// niri without `--session` sets no logind hint, so DMS's lock screen decides: locked
/// refuses the lease, unlocked allows it, and locked again refuses the holder's next action.
#[tokio::test]
async fn dms_decides_the_lock_when_logind_cant() {
    let fixture = Fixture::new("lease-dms");
    fixture.program("dms", "exit 0");
    let shell = dms::start(&fixture, dms::LOCKED);
    let mut niri = Niri::start(&fixture);
    let mut server = Server::start(&fixture).await;
    let stream = niri.stream().await;
    stream.initial(&[window_on(1, Some("a"), 1, true)]);
    stream.workspaces(1);
    let lock = server.structured("status").await["lock"].clone();
    assert_eq!(lock["state"], "locked", "{lock}");
    assert_eq!(lock["source"], "dms", "{lock}");
    assert!(lock["logind_error"].is_string(), "{lock}");
    let (name, _) = tool_error(&server.call("acquire_desktop", json!({})).await);
    assert_eq!(name, "screen_locked");
    shell.set(dms::UNLOCKED);
    server.structured("acquire_desktop").await;
    let unlocked = server.structured("status").await["lock"].clone();
    assert_eq!(unlocked["state"], "unlocked", "{unlocked}");
    assert_eq!(unlocked["source"], "dms", "{unlocked}");
    shell.set(dms::LOCKED);
    let refused = server.call("focus", json!({"window_id": 1})).await;
    assert_eq!(tool_error(&refused).0, "screen_locked", "{refused}");
    assert!(!niri.sent_action());
}

/// DMS is the only source and answers every read 300 ms late, saying unlocked. That is too
/// late to act on, but the screen isn't locked: `lock_stale` has the agent try once more,
/// where `screen_locked` has it stop. Once DMS answers in time again, the retry goes out.
#[tokio::test]
async fn a_slow_dms_shell_is_a_stale_lock_not_a_locked_screen() {
    let fixture = Fixture::new("lease-dms-slow");
    fixture.program("dms", "exit 0");
    let shell = dms::start(&fixture, dms::UNLOCKED);
    let mut niri = Niri::start(&fixture);
    moves_focus(&niri);
    let mut server = Server::start(&fixture).await;
    let stream = niri.stream().await;
    stream.initial(&[
        window_on(1, Some("a"), 1, true),
        window_on(2, Some("b"), 1, false),
    ]);
    server.structured("acquire_desktop").await;
    let focus = json!({"window_id": 2});
    shell.delay(Duration::from_millis(300));
    let (name, detail) = tool_error(&server.call("focus", focus.clone()).await);
    assert_eq!(name, "lock_stale", "{detail}");
    assert!(!niri.sent_action());
    shell.delay(Duration::ZERO);
    let retried = server.call("focus", focus).await;
    assert_eq!(retried["isError"], false, "{retried}");
}

/// DMS installed without a running shell for the display: the state stays unknown, and
/// `status` says why.
#[tokio::test]
async fn a_dms_without_a_shell_leaves_the_lock_unknown() {
    let fixture = Fixture::new("lease-dms-gone");
    fixture.program("dms", "exit 0");
    let mut niri = Niri::start(&fixture);
    let mut server = Server::start(&fixture).await;
    let stream = niri.stream().await;
    stream.initial(&[window_on(1, Some("a"), 1, true)]);
    stream.workspaces(1);
    let lock = server.structured("status").await["lock"].clone();
    assert_eq!(lock["state"], "unknown", "{lock}");
    let why = lock["dms_error"].as_str().unwrap_or_default();
    assert!(why.contains("no running DMS shell"), "{lock}");
    let (name, _) = tool_error(&server.call("acquire_desktop", json!({})).await);
    assert_eq!(name, "screen_locked");
}

/// A stale instance without a start time names a PID since reused by the unlocked
/// shell of a different display. Its answer must never grant this display's lease.
#[tokio::test]
async fn a_reused_dms_pid_cannot_unlock_another_display() {
    let fixture = Fixture::new("lease-dms-pid");
    fixture.program("dms", "exit 0");
    dms::start_with_reused_pid(&fixture);
    let mut niri = Niri::start(&fixture);
    let mut server = Server::start(&fixture).await;
    let stream = niri.stream().await;
    stream.initial(&[window_on(1, Some("a"), 1, true)]);
    stream.workspaces(1);
    let lock = server.structured("status").await["lock"].clone();
    assert_eq!(lock["state"], "unknown", "{lock}");
    let (name, _) = tool_error(&server.call("acquire_desktop", json!({})).await);
    assert_eq!(name, "screen_locked");
}

/// A DMS shell that takes the connection and never answers, under `niri --session`:
/// logind's answer decides, and actions go out. `activate_element` has the least time for
/// it: its last checks read the lock twice and must end within 250 ms, and the app takes 60
/// of them. With DMS waited for 100 ms each time it was `element_busy`, and with seconds
/// every action was `lock_stale`.
#[tokio::test]
async fn a_silent_dms_shell_doesnt_hold_up_actions_logind_answers_for() {
    let mut fixture = Fixture::new("lease-dms-silent");
    fixture.program("dms", "exit 0");
    fixture.program("loginctl", "echo no");
    dms::start_silent(&fixture);
    let (_bus, app) = atspi::start(&mut fixture, &["/frame"], objects()).await;
    let backend = fixture.path("run/backend.sock");
    let mut niri = Niri::listen(&backend);
    moves_focus(&niri);
    let windows = [app_window(WINDOW, false), window_on(2, Some("b"), 1, true)];
    niri.set_windows(&windows, &[workspace()]);
    let _relay = NiriProcess::in_session(&fixture, &backend).await;
    let mut server = Server::start(&fixture).await;
    let stream = niri.stream().await;
    stream.initial(&windows);
    server.structured("acquire_desktop").await;
    let focused = server.call("focus", json!({"window_id": WINDOW})).await;
    assert_eq!(focused["isError"], false, "{focused}");
    let lock = server.structured("status").await["lock"].clone();
    assert_eq!(lock["source"], "logind", "{lock}");
    let why = lock["dms_error"].as_str().unwrap_or_default();
    assert!(why.contains("didn't answer"), "{lock}");

    let listing = json!({"window_id": WINDOW, "role": "button", "format": "json"});
    let listed = server.structured_with("elements", listing).await;
    let button = listed["elements"][0]["element_ref"].clone();
    app.slow_on("GetRole", "/button", Duration::from_millis(60));
    let activate = json!({"element": button, "expect": {"window_id": WINDOW}});
    let activated = server.call("activate_element", activate).await;
    assert_eq!(activated["isError"], false, "{activated}");
    assert_eq!(app.calls("DoAction"), 1);
}

/// niri restarted under a new socket: a server for the new instance has a lease and flags
/// of its own, while what the old one left stays where it was, for a human to look at. The
/// old server's guardian, ending with it, sends nothing to the new niri for its marker.
#[tokio::test]
async fn a_restarted_niri_shares_nothing_with_the_old_instance() {
    let mut fixture = Fixture::new("lease-restart");
    fixture.program("noctalia", "exit 0");
    let _noctalia = noctalia::start(&fixture, UNLOCKED);
    let mut old_niri = Niri::start(&fixture);
    let mut old = Server::start(&fixture).await;
    let old_stream = old_niri.stream().await;
    old_stream.initial(&[window_on(1, Some("a"), 1, true)]);
    old_stream.workspaces(1);
    old.structured("acquire_desktop").await;
    let serving = old.serving_pid().await;
    let guardian = guardian(serving);
    let marker = fixture.path("run/niri-computer-use/niri.test/input-dirty");
    let releasable = json!({
        "operation": "drag", "phase": "pending", "server_pid": serving,
        "since": "2026-10-10T00:00:00.000Z", "buttons": [272]
    })
    .to_string();
    std::fs::write(&marker, &releasable).unwrap();

    drop((old_stream, old_niri));
    std::fs::remove_file(fixture.niri_socket()).unwrap();
    let restarted = fixture.path("run/niri.restarted.sock");
    let mut new_niri = Niri::listen(&restarted);
    let old_socket = fixture.niri_socket();
    fixture.set("NIRI_SOCKET", &restarted);
    let mut new = Server::start(&fixture).await;
    let new_stream = new_niri.stream().await;
    new_stream.initial(&[window_on(1, Some("a"), 1, true)]);
    new_stream.workspaces(1);
    assert!(run(&fixture, "stop").await.status.success());
    assert_eq!(new.structured("status").await["stop"], true);
    assert_eq!(old.structured("status").await["stop"], false);
    assert!(run(&fixture, "resume").await.status.success());
    new.structured("acquire_desktop").await;

    // The old instance's socket is gone, so nothing resolves to it any more.
    fixture.set("NIRI_SOCKET", old_socket);
    let recover = run(&fixture, "recover").await;
    assert!(!recover.status.success(), "{recover:?}");
    let stderr = String::from_utf8_lossy(&recover.stderr);
    assert!(stderr.contains("can't be resolved"), "{stderr}");
    assert!(marker.exists());
    let release = json!({"restore_focus": false});
    assert_eq!(
        old.structured_with("release_desktop", release).await["released"],
        true
    );
    assert_eq!(new.structured("status").await["lease"]["held_by_me"], true);

    if shared_mode() {
        kill(serving);
    } else {
        old.kill().await;
    }
    assert!(eventually(WAIT, || exited(guardian)).await);
    assert!(!new_niri.connected_from(guardian));
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), releasable);
}

/// A `notify-send` that records its arguments and the call, then answers with what
/// `$DIR/answer` holds: an action key, or nothing for a dismissed prompt.
/// A `notify-send` that answers prompts from `$DIR/answer` and counts them. The
/// notification a granted lease sends has no Allow action, so it isn't counted.
fn prompt(fixture: &Fixture) {
    fixture.program(
        "notify-send",
        r#"case "$*" in *--action=allow=Allow*) ;; *) exit 0 ;; esac; printf '%s\n' "$@" > "$DIR/notify-send.args"; echo >> "$DIR/notify-send.calls"; cat "$DIR/answer""#,
    );
}

fn prompts(fixture: &Fixture) -> usize {
    std::fs::read_to_string(fixture.path("notify-send.calls"))
        .unwrap_or_default()
        .lines()
        .count()
}

#[tokio::test]
async fn with_confirm_lease_only_the_users_allow_grants_the_lease() {
    let fixture = Fixture::new("lease-confirm");
    let _niri = NiriProcess::unlocked(&fixture).await;
    prompt(&fixture);
    std::fs::create_dir_all(fixture.path("config/niri-computer-use")).unwrap();
    std::fs::write(
        fixture.path("config/niri-computer-use/policy.toml"),
        "confirm_lease = true\n",
    )
    .unwrap();
    let mut server = Server::start(&fixture).await;
    let status = server.structured("status").await;
    assert_eq!(
        status["confirm_lease"],
        json!({"enabled": true, "source": "policy", "error": null})
    );

    for answer in ["deny\n", ""] {
        std::fs::write(fixture.path("answer"), answer).unwrap();
        let (name, detail) = tool_error(&server.call("acquire_desktop", json!({})).await);
        assert_eq!(name, "lease_declined", "{answer:?}: {detail}");
        assert_eq!(
            server.structured("status").await["lease"]["holder"],
            Value::Null
        );
    }
    std::fs::write(fixture.path("answer"), "allow\n").unwrap();
    let held = server.structured("acquire_desktop").await;
    let label = format!("{CLIENT}/{}", server.pid);
    assert_eq!(held["holder"]["label"], label.as_str());
    let body = fixture.args("notify-send").join("\n");
    let asked = format!(
        "A client that calls itself \"{CLIENT}\", process {}, asks",
        server.pid
    );
    assert!(body.contains(&asked), "{body}");
    // Asking again while holding the lease asks the user nothing.
    assert_eq!(server.structured("acquire_desktop").await, held);
    assert_eq!(prompts(&fixture), 3);
    let errors: Vec<Value> = fixture
        .audit_lines()
        .into_iter()
        .filter(|line| line["tool"] == "acquire_desktop")
        .map(|line| line["error"].clone())
        .collect();
    assert_eq!(
        errors,
        [
            json!("lease_declined"),
            json!("lease_declined"),
            Value::Null,
            Value::Null
        ]
    );
}

/// A granted lease puts one notification on the desktop that names the client. Taking it
/// again while holding it, or again after giving it back, within five minutes sends none.
/// `acquire_desktop` doesn't wait for it: the notification here goes out only once the
/// first result has come back.
#[tokio::test]
async fn a_granted_lease_notifies_the_user_once() {
    let fixture = Fixture::new("lease-notice");
    let _niri = NiriProcess::unlocked(&fixture).await;
    fixture.program(
        "notify-send",
        r#"await_file go && printf '%s\n' "$4" >> "$DIR/notices""#,
    );
    let mut server = Server::start(&fixture).await;
    server.structured("acquire_desktop").await;
    std::fs::write(fixture.path("go"), "").unwrap();
    server.structured("acquire_desktop").await;
    let released = json!({"restore_focus": false});
    server.call("release_desktop", released).await;
    server.structured("acquire_desktop").await;

    let notices = || std::fs::read_to_string(fixture.path("notices")).unwrap_or_default();
    assert!(eventually(Duration::from_secs(5), || !notices().is_empty()).await);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let notices = notices();
    assert_eq!(notices.lines().count(), 1, "{notices}");
    assert!(
        notices.contains("took the niri-computer-use lease"),
        "{notices}"
    );
    let status = server.structured("status").await;
    assert_eq!(status["lease_notice_error"], Value::Null);
}

/// In shared mode both clients share one engine, which must ask for the client whose own
/// settings turn `confirm_lease` on, and only for it.
#[tokio::test]
async fn the_variable_asks_for_its_own_clients_lease_only() {
    let mut fixture = Fixture::new("lease-confirm-env");
    let _niri = NiriProcess::unlocked(&fixture).await;
    prompt(&fixture);
    std::fs::write(fixture.path("answer"), "deny\n").unwrap();
    fixture.set("NIRI_COMPUTER_USE_CONFIRM_LEASE", "1");
    let mut asking = Server::start(&fixture).await;
    fixture.unset("NIRI_COMPUTER_USE_CONFIRM_LEASE");
    let mut trusting = Server::start(&fixture).await;

    assert_eq!(
        asking.structured("status").await["confirm_lease"]["source"],
        "env"
    );
    assert_eq!(
        trusting.structured("status").await["confirm_lease"]["enabled"],
        false
    );
    let (name, _) = tool_error(&asking.call("acquire_desktop", json!({})).await);
    assert_eq!(name, "lease_declined");
    trusting.structured("acquire_desktop").await;
    assert_eq!(prompts(&fixture), 1);
}

/// While the user hasn't answered, other clients see the asking client as a pending holder,
/// and releasing the lease they don't hold doesn't wait for that answer.
#[tokio::test]
async fn a_prompt_waiting_for_the_user_shows_a_pending_holder_and_holds_no_one_up() {
    let mut fixture = Fixture::new("lease-confirm-pending");
    let _niri = NiriProcess::unlocked(&fixture).await;
    fixture.program(
        "notify-send",
        r#"echo >> "$DIR/notify-send.calls"; await_file answer; cat "$DIR/answer""#,
    );
    fixture.set("NIRI_COMPUTER_USE_CONFIRM_LEASE", "1");
    let mut asking = Server::start(&fixture).await;
    fixture.unset("NIRI_COMPUTER_USE_CONFIRM_LEASE");
    let mut other = Server::start(&fixture).await;
    let acquire = asking.start_call("acquire_desktop", json!({})).await;
    assert!(eventually(WAIT, || fixture.path("notify-send.calls").exists()).await);

    let pending = other.structured("status").await["lease"]["holder"].clone();
    assert_eq!(pending["label"], format!("{CLIENT}/{}", asking.pid));
    assert_eq!(pending["pending"], true, "{pending}");
    let started = Instant::now();
    let released = other
        .structured_with("release_desktop", json!({"restore_focus": false}))
        .await;
    assert_eq!(released["released"], false, "{released}");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );

    std::fs::write(fixture.path("answer.new"), "allow\n").unwrap();
    std::fs::rename(fixture.path("answer.new"), fixture.path("answer")).unwrap();
    let held = report(&asking.response(acquire).await["result"]);
    assert_eq!(held["holder"]["label"], pending["label"], "{held}");
    assert_eq!(held["holder"].get("pending"), None, "{held}");
    assert_eq!(
        other.structured("status").await["lease"]["holder"],
        held["holder"]
    );
}

/// The user can take a minute to answer, so an Allow is followed by the same readiness
/// checks as before the prompt: a screen locked meanwhile refuses the lease.
#[tokio::test]
async fn a_screen_locked_while_the_user_answers_refuses_the_lease() {
    let mut fixture = Fixture::new("lease-confirm-locked");
    let _niri = NiriProcess::unlocked(&fixture).await;
    fixture.program(
        "loginctl",
        r#"if [ -e "$DIR/locked" ]; then echo yes; else echo no; fi"#,
    );
    fixture.program("notify-send", r#": > "$DIR/locked"; echo allow"#);
    fixture.set("NIRI_COMPUTER_USE_CONFIRM_LEASE", "1");
    let mut server = Server::start(&fixture).await;

    let (name, detail) = tool_error(&server.call("acquire_desktop", json!({})).await);
    assert_eq!(name, "screen_locked", "{detail}");
    assert!(fixture.path("locked").exists());
    let status = server.structured("status").await;
    assert_eq!(status["lease"]["holder"], Value::Null, "{status}");
}
