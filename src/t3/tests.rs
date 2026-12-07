use std::net::{Ipv4Addr, TcpListener};

use super::*;
use crate::{
    config::{KEYS, SendTemplate},
    device::{ButtonEvent, ButtonState, ButtonTarget, ButtonTargets, Press},
    state::Face,
};

const FIXTURE: &str = include_str!("../../tests/fixtures/controls.json");
const TIMEOUT: Duration = Duration::from_secs(3);

fn read_json(peer: &mut WebSocket<TcpStream>) -> Result<Value> {
    let message = peer.read()?.into_text()?;
    Ok(serde_json::from_str(&message)?)
}

fn write_json(peer: &mut WebSocket<TcpStream>, data: Value) -> Result<()> {
    peer.send(Message::Text(data.to_string().into()))?;
    Ok(())
}

fn chunk(id: &str, item: Value) -> Value {
    json!({ "_tag": "Chunk", "requestId": id, "values": [item] })
}

fn success(id: &str, value: Value) -> Value {
    json!({ "_tag": "Exit", "requestId": id, "exit": { "_tag": "Success", "value": value } })
}

fn assert_request(actual: &Value, id: &str, tag: &str, expected: Value) {
    let mut expected =
        json!({ "_tag": "Request", "id": id, "tag": tag, "headers": [], "payload": expected });
    for field in ["commandId", "threadId", "messageId"] {
        let value = &actual["payload"][field];
        if expected["payload"][field] == "<uuid>" {
            let uuid = value.as_str().expect("UUID is a string");
            assert_eq!(
                uuid.split('-').map(str::len).collect::<Vec<_>>(),
                [8, 4, 4, 4, 12]
            );
            assert!(
                uuid.bytes()
                    .all(|byte| byte == b'-' || byte.is_ascii_hexdigit())
            );
            assert_eq!(uuid.as_bytes()[14], b'4');
            assert!(matches!(uuid.as_bytes()[19], b'8' | b'9' | b'a' | b'b'));
            expected["payload"][field] = value.clone();
        }
    }
    assert_eq!(actual, &expected);
}

async fn current_view(
    updates: &mut watch::Receiver<Option<View>>,
    matches: impl Fn(&View) -> bool,
) -> Result<View> {
    tokio::time::timeout(
        TIMEOUT,
        updates.wait_for(|value| value.as_ref().is_some_and(&matches)),
    )
    .await??
    .clone()
    .context("expected a view")
}

/// The T3 Code client under test, on a real loopback WebSocket, and the
/// test's side of it.
struct Harness {
    commands: Commands,
    updates: watch::Receiver<Option<View>>,
    opened: async_mpsc::UnboundedReceiver<ThreadLink>,
    peer: WebSocket<TcpStream>,
    client: thread::JoinHandle<Result<()>>,
}

/// Whether the client under test runs the deck's controls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Controls {
    Shown,
    Hidden,
}

fn connect(limits: UsageLimits, controls: Controls) -> Result<Harness> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let address = listener.local_addr()?;
    let stream = TcpStream::connect(address)?;
    let (commands, queue) = command_channel()?;
    let (views, updates) = watch::channel(None);
    let (opens, opened) = async_mpsc::unbounded_channel();
    let client = thread::spawn(move || -> Result<()> {
        let mut stream = DeadlineStream::new(stream, Instant::now() + TIMEOUT);
        stream.wake_on(Arc::clone(&queue.wake))?;
        let (mut socket, _) = ws::client::client(format!("ws://{address}/"), stream)
            .map_err(|_| anyhow!("upgrade fixture socket"))?;
        let mut board = Board::default();
        let controls =
            (controls == Controls::Shown).then(|| ControlSession::new(&mut board, &opens));
        subscribe(&mut socket, &views, limits, &queue, controls)
    });
    let (stream, _) = listener.accept()?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    let peer = ws::accept(stream).context("accept fixture socket")?;
    Ok(Harness {
        commands,
        updates,
        opened,
        peer,
        client,
    })
}

fn refresh_frame(id: &str, payload: Value) -> Value {
    json!({ "_tag": "Request", "id": id, "tag": "server.refreshProviders", "payload": payload, "headers": [] })
}

#[tokio::test]
async fn control_frames_use_one_idle_socket_and_report_a_correlated_refusal() -> Result<()> {
    let Harness {
        commands,
        mut updates,
        mut opened,
        mut peer,
        client,
    } = connect(UsageLimits::Hidden, Controls::Shown)?;

    let fixture: Value = serde_json::from_str(FIXTURE)?;
    assert_eq!(read_json(&mut peer)?["tag"], "orchestration.subscribeShell");
    assert_eq!(read_json(&mut peer)?["tag"], "subscribeServerConfig");
    let send_snapshot = |peer: &mut WebSocket<TcpStream>, snapshot: Value| -> Result<()> {
        write_json(
            peer,
            chunk("shell", json!({"kind": "snapshot", "snapshot": snapshot})),
        )?;
        assert_eq!(read_json(peer)?, json!({"_tag":"Ack","requestId":"shell"}));
        Ok(())
    };
    send_snapshot(&mut peer, fixture["snapshot"].clone())?;
    write_json(
        &mut peer,
        chunk(
            "config",
            json!({"type":"snapshot", "config":fixture["serverConfig"]}),
        ),
    )?;
    assert_eq!(
        read_json(&mut peer)?,
        json!({"_tag":"Ack","requestId":"config"})
    );
    let view = current_view(&mut updates, |_| true).await?;
    let controls = view.controls.context("controls should be visible")?;
    assert_eq!(controls.thread_id.as_deref(), Some("selected"));

    let press = |index, control, thread: Option<&str>, held| {
        commands.send(Input::Press {
            index,
            control,
            thread: thread.map(str::to_owned),
            held,
        })
    };
    let tap = Duration::ZERO;
    let selected = Some("selected");
    let dispatch = "orchestration.dispatchCommand";

    // A partial server frame forces the client into another underlying
    // read. The button must wake that read without a heartbeat or deadline.
    peer.get_mut().write_all(&[0x81])?;
    let start = Instant::now();
    press(8, Control::Model, selected, tap)?;
    let actual = read_json(&mut peer)?;
    let latency = start.elapsed();
    // No wall-clock bound: a missed wake fails on the peer's read timeout.
    eprintln!("Idle WebSocket command arrived in {latency:?}");
    assert_request(
        &actual,
        "control-1",
        dispatch,
        json!({
            "type":"thread.model-selection.set", "commandId":"<uuid>", "threadId":"selected",
            "modelSelection":{"instanceId":"claudeAgent","model":"cinder","options":[
                {"id":"fastMode","value":true}, {"id":"effort","value":"medium"}
            ]}
        }),
    );
    // Complete the interrupted frame with an ignored diagnostic message.
    let remainder = br#"{"_tag":"Pong"}"#;
    peer.get_mut()
        .write_all(&[u8::try_from(remainder.len())?])?;
    peer.get_mut().write_all(remainder)?;
    write_json(&mut peer, success("control-1", json!({"sequence":11})))?;
    // Round-trip a frame so the reply is handled before the next press.
    write_json(&mut peer, chunk("config", json!({"type":"ignored"})))?;
    assert_eq!(read_json(&mut peer)?["requestId"], "config");

    // Accepted at sequence 11, but the shell still reports atlas: an Effort
    // press now would resend atlas and undo the Model press.
    press(9, Control::Effort, selected, tap)?;
    current_view(&mut updates, |view| {
        view.controls
            .as_ref()
            .is_some_and(|controls| controls.feedback[9] == Some("Waiting"))
    })
    .await?;
    write_json(&mut peer, chunk("config", json!({"type":"ignored"})))?;
    assert_eq!(
        read_json(&mut peer)?,
        json!({"_tag":"Ack","requestId":"config"}),
        "Effort must not dispatch before the shell reports the new model"
    );
    let mut switched = fixture["snapshot"]["threads"][0].clone();
    switched["modelSelection"] = json!({"instanceId":"claudeAgent","model":"cinder","options":[
        {"id":"fastMode","value":true}, {"id":"effort","value":"medium"}
    ]});
    write_json(
        &mut peer,
        chunk(
            "shell",
            json!({"kind":"thread.updated", "sequence":11, "location":"active", "thread":switched}),
        ),
    )?;
    assert_eq!(read_json(&mut peer)?["requestId"], "shell");
    current_view(&mut updates, |view| {
        view.controls.as_ref().is_some_and(|controls| {
            controls.faces[1].label.contains("Cinder") || controls.faces[1].label.contains("cinder")
        })
    })
    .await?;

    press(9, Control::Effort, selected, tap)?;
    assert_request(
        &read_json(&mut peer)?,
        "control-2",
        dispatch,
        json!({
            "type":"thread.model-selection.set", "commandId":"<uuid>", "threadId":"selected",
            "modelSelection":{"instanceId":"claudeAgent","model":"cinder","options":[
                {"id":"fastMode","value":true}, {"id":"effort","value":"high"}
            ]}
        }),
    );
    write_json(&mut peer, success("control-2", json!({"sequence":12})))?;
    // The owner switches the thread back to Atlas in T3 Code; Claude here
    // has no Plan mode, and the Plan press below needs one.
    write_json(
        &mut peer,
        chunk(
            "shell",
            json!({"kind":"thread.updated", "sequence":13, "location":"active", "thread":fixture["snapshot"]["threads"][0]}),
        ),
    )?;
    assert_eq!(read_json(&mut peer)?["requestId"], "shell");
    current_view(&mut updates, |view| {
        view.controls
            .as_ref()
            .is_some_and(|controls| controls.faces[1].label.contains("Atlas"))
    })
    .await?;

    let targets = ButtonTargets::default();
    let send_prompt = Control::Send(SendTemplate::Continue);
    targets.show(
        10,
        Some(ButtonTarget::Control(send_prompt, Some("selected".into()))),
    );
    let mut buttons = ButtonState::default();
    for (held_ms, intent, id) in [(499, "auto", "control-3"), (500, "restart", "control-4")] {
        let down_at = Instant::now();
        assert!(
            buttons
                .transition(10, Press::Down, down_at, &targets)
                .is_none()
        );
        let up_at = down_at + Duration::from_millis(held_ms);
        let ButtonEvent::Control {
            index,
            control,
            thread,
            held,
        } = buttons
            .transition(10, Press::Up, up_at, &targets)
            .context("send on key up")?
        else {
            panic!("send key should produce a control press");
        };
        assert!(buttons.transition(10, Press::Up, up_at, &targets).is_none());
        press(index, control, thread.as_deref(), held)?;
        let view = current_view(&mut updates, |view| {
            view.controls
                .as_ref()
                .is_some_and(|controls| controls.review.is_some())
        })
        .await?;
        let Face::ControlReview(card) = Face::for_key(
            10,
            &Key::Send {
                template: SendTemplate::Continue,
            },
            Some(&view),
        ) else {
            panic!("first press should show the Send review");
        };
        assert_eq!(card.restart, intent == "restart");
        assert_eq!(card.title, "Opened in T3 Code");
        assert_eq!(card.text, "Continue.");
        tokio::time::sleep(Duration::from_millis(750)).await;
        press(
            index,
            control,
            thread.as_deref(),
            Duration::from_millis(999 - held_ms),
        )?;
        let frame = read_json(&mut peer)?;
        assert_request(
            &frame,
            id,
            dispatch,
            json!({
                "type":"message.dispatch", "commandId":"<uuid>", "messageId":"<uuid>", "threadId":"selected",
                "text":"Continue.", "createdBy":"user", "creationSource":"mobile", "attachments":[],
                "dispatchMode":{"type":"start_immediately"}, "deliveryIntent":intent
            }),
        );
        assert_ne!(frame["payload"]["commandId"], frame["payload"]["messageId"]);
        write_json(&mut peer, success(id, json!({"sequence":13})))?;
        // Round-trip an incoming frame before pressing the same key again.
        write_json(&mut peer, chunk("config", json!({"type":"ignored"})))?;
        assert_eq!(read_json(&mut peer)?["requestId"], "config");
        current_view(&mut updates, |view| {
            view.controls
                .as_ref()
                .is_some_and(|controls| controls.review.is_none())
        })
        .await?;
    }

    press(11, Control::Plan, selected, tap)?;
    assert_request(
        &read_json(&mut peer)?,
        "control-5",
        dispatch,
        json!({
            "type":"thread.interaction-mode.set", "commandId":"<uuid>", "threadId":"selected", "interactionMode":"plan"
        }),
    );
    let mut urgent = fixture["snapshot"]["threads"][1].clone();
    urgent["opens"] = json!({"openedAt":1796296200000i64});
    urgent["modelSelection"] = json!({"instanceId":"codex","model":"atlas"});
    urgent["interactionMode"] = json!("plan");
    write_json(
        &mut peer,
        chunk(
            "shell",
            json!({"kind":"thread.updated", "sequence":15, "location":"active", "thread":urgent}),
        ),
    )?;
    assert_eq!(read_json(&mut peer)?["requestId"], "shell");
    current_view(&mut updates, |view| {
        view.controls
            .as_ref()
            .is_some_and(|controls| controls.thread_id.as_deref() == Some("urgent"))
    })
    .await?;
    press(11, Control::Plan, Some("urgent"), tap)?;
    assert_request(
        &read_json(&mut peer)?,
        "control-6",
        dispatch,
        json!({
            "type":"thread.interaction-mode.set", "commandId":"<uuid>", "threadId":"urgent", "interactionMode":"default"
        }),
    );
    write_json(&mut peer, success("control-6", json!({"sequence":16})))?;
    let refused: Value =
        serde_json::from_str(include_str!("../../tests/fixtures/operate-refused.json"))?;
    write_json(
        &mut peer,
        json!([
            {"_tag":"Exit","requestId":"control-999","exit":refused},
            chunk("config", json!({"type":"ignored"}))
        ]),
    )?;
    assert_eq!(read_json(&mut peer)?["requestId"], "config");
    assert_eq!(
        updates
            .borrow()
            .as_ref()
            .unwrap()
            .controls
            .as_ref()
            .unwrap()
            .feedback,
        [None; KEYS]
    );
    write_json(
        &mut peer,
        json!({"_tag":"Exit","requestId":"control-5","exit":refused}),
    )?;
    let view = current_view(&mut updates, |view| {
        view.controls
            .as_ref()
            .is_some_and(|controls| controls.feedback[11].is_some())
    })
    .await?;
    assert_eq!(
        Face::for_key(11, &Key::Plan, Some(&view)),
        Face::ControlResult("Read-only")
    );
    assert!(matches!(
        Face::for_key(8, &Key::Model, Some(&view)),
        Face::Control(_)
    ));
    let preview = crate::render::Renderer::new()?;
    assert_ne!(
        preview.jpeg(
            &Face::for_key(11, &Key::Plan, Some(&view)),
            crate::render::Phase::Normal
        )?,
        preview.jpeg(
            &Face::for_key(8, &Key::Model, Some(&view)),
            crate::render::Phase::Normal
        )?
    );

    commands.send(Input::Select(ThreadLink {
        environment_id: "test-environment".into(),
        thread_id: "selected".into(),
    }))?;
    current_view(&mut updates, |view| {
        view.controls
            .as_ref()
            .is_some_and(|controls| controls.thread_id.as_deref() == selected)
    })
    .await?;
    press(7, Control::New, selected, tap)?;
    let actual = read_json(&mut peer)?;
    assert_request(
        &actual,
        "control-7",
        "orchestration.launchThread",
        json!({
            "commandId":"<uuid>", "creationSource":"mobile", "threadId":"<uuid>", "projectId":"project-focus",
            "title":"New thread", "generateTitle":false,
            "modelSelection":{"instanceId":"claudeAgent","model":"cinder"},
            "runtimeMode":"approval-required", "interactionMode":"default", "workspaceStrategy":{"type":"root"}
        }),
    );
    let new_thread = actual["payload"]["threadId"]
        .as_str()
        .context("new thread ID")?;
    let mut row = fixture["snapshot"]["threads"][0].clone();
    row["id"] = json!(new_thread);
    row["opens"] = Value::Null;
    write_json(
        &mut peer,
        json!([
            chunk(
                "shell",
                json!({"kind":"thread.updated", "sequence":20, "location":"active", "thread":row})
            ),
            success("control-7", json!({"threadId":new_thread}))
        ]),
    )?;
    assert_eq!(read_json(&mut peer)?["requestId"], "shell");
    assert_request(
        &read_json(&mut peer)?,
        "control-8",
        dispatch,
        json!({
            "type":"thread.visit", "threadId":new_thread, "commandId":"<uuid>",
            "visitedAt":"2026-12-03T10:00:00.000Z", "opened":true
        }),
    );
    let link = tokio::time::timeout(TIMEOUT, opened.recv())
        .await?
        .context("desktop open event")?;
    assert_eq!(link.thread_id, new_thread);
    assert_eq!(link.environment_id, "test-environment");
    current_view(&mut updates, |view| {
        view.controls
            .as_ref()
            .is_some_and(|controls| controls.thread_id.as_deref() == Some(new_thread))
    })
    .await?;

    send_snapshot(
        &mut peer,
        json!({"threads":[], "projects":[], "snapshotSequence":21}),
    )?;
    current_view(&mut updates, |view| {
        view.controls
            .as_ref()
            .is_some_and(|controls| controls.thread_id.is_none())
    })
    .await?;
    press(7, Control::New, None, tap)?;
    assert_request(
        &read_json(&mut peer)?,
        "control-9",
        "projects.ensureScratch",
        json!({}),
    );
    write_json(
        &mut peer,
        success("control-9", json!({"projectId":"scratch"})),
    )?;
    assert_request(
        &read_json(&mut peer)?,
        "control-10",
        "orchestration.launchThread",
        json!({
            "commandId":"<uuid>", "creationSource":"mobile", "threadId":"<uuid>", "projectId":"scratch",
            "title":"New thread", "generateTitle":false, "modelSelection":{"instanceId":"codex","model":"nova"},
            "runtimeMode":"full-access", "interactionMode":"default", "workspaceStrategy":{"type":"root"}
        }),
    );

    // No server activity is needed for the 1.2-second result face to expire.
    current_view(&mut updates, |view| {
        view.controls
            .as_ref()
            .is_some_and(|controls| controls.feedback == [None; KEYS])
    })
    .await?;
    peer.close(None)?;
    let end = client.join().expect("fixture socket thread panicked");
    assert!(end.is_err_and(|error| error.to_string().contains("closed the WebSocket")));
    Ok(())
}

fn full() -> Value {
    json!({ "workspaceSnapshotsOnDemand": true, "omitProviders": true })
}

fn limits_only() -> Value {
    json!({ "limitsOnly": true, "omitProviders": true, "workspaceSnapshotsOnDemand": true })
}

#[test]
fn only_every_third_scheduled_refresh_checks_provider_health() {
    let start = Instant::now();
    let mut refresher = Refresher::new(Some(start));
    let mut at = start;
    for number in 1..=7 {
        assert_eq!(refresher.deadline(), Some(at));
        assert!(refresher.due(at - Duration::from_millis(1)).is_none());
        // Health checks are a full refresh: the first after connect, then
        // every 15 minutes. The ones between only rescan limits.
        let payload = if number % 3 == 1 {
            full()
        } else {
            limits_only()
        };
        assert_eq!(
            refresher.due(at),
            Some(refresh_frame(&format!("limits-{number}"), payload)),
            "scheduled refresh {number}"
        );
        at += Duration::from_secs(5 * 60);
    }
    assert!(Refresher::new(None).due(start).is_none());
    assert!(Refresher::new(None).press(start).is_none());
}

#[tokio::test]
async fn a_weekly_key_press_sends_one_full_refresh_while_the_last_is_in_flight() -> Result<()> {
    let Harness {
        commands,
        mut updates,
        mut peer,
        client,
        ..
    } = connect(UsageLimits::Shown, Controls::Hidden)?;
    let fixture: Value = serde_json::from_str(FIXTURE)?;
    assert_eq!(read_json(&mut peer)?["tag"], "orchestration.subscribeShell");
    let config = read_json(&mut peer)?;
    assert_eq!(config["tag"], "subscribeServerConfig");
    assert_eq!(config["payload"]["usageLimitSources"], true);
    write_json(
        &mut peer,
        chunk(
            "shell",
            json!({"kind":"snapshot", "snapshot":fixture["snapshot"]}),
        ),
    )?;
    assert_eq!(read_json(&mut peer)?["requestId"], "shell");
    write_json(
        &mut peer,
        chunk(
            "config",
            json!({"type":"snapshot", "config":fixture["serverConfig"]}),
        ),
    )?;
    assert_eq!(read_json(&mut peer)?["requestId"], "config");
    // The first scheduled refresh goes out once both snapshots are in.
    assert_eq!(read_json(&mut peer)?, refresh_frame("limits-1", full()));
    current_view(&mut updates, |_| true).await?;

    commands.send(Input::Refresh)?;
    assert_eq!(read_json(&mut peer)?, refresh_frame("refresh-1", full()));
    // A second press while the first is unanswered starts nothing.
    commands.send(Input::Refresh)?;
    write_json(&mut peer, success("refresh-1", json!({})))?;
    write_json(&mut peer, chunk("config", json!({"type":"ignored"})))?;
    assert_eq!(read_json(&mut peer)?["requestId"], "config");
    commands.send(Input::Refresh)?;
    assert_eq!(read_json(&mut peer)?, refresh_frame("refresh-2", full()));

    peer.close(None)?;
    let end = client.join().expect("fixture socket thread panicked");
    assert!(end.is_err_and(|error| error.to_string().contains("closed the WebSocket")));
    Ok(())
}

/// The token BareDeck's fake `t3` issues.
#[cfg(unix)]
pub(crate) const ISSUED: &str = "issued-token";

/// A directory for one token test, with a stand-in for T3 Code's `t3` that
/// prints `ISSUED` and counts its runs in `issued`.
#[cfg(unix)]
pub(crate) fn token_scratch(name: &str) -> Result<(std::path::PathBuf, Tokens)> {
    use std::os::unix::fs::PermissionsExt;
    let directory = std::env::temp_dir().join(format!("baredeck-t3-{name}-{}", std::process::id()));
    if directory.exists() {
        std::fs::remove_dir_all(&directory)?;
    }
    std::fs::create_dir_all(&directory)?;
    let t3 = directory.join("t3");
    std::fs::write(
        &t3,
        format!("#!/bin/sh\necho run >> \"$(dirname \"$0\")/issued\"\nprintf '{ISSUED}\\n'\n"),
    )?;
    std::fs::set_permissions(&t3, std::fs::Permissions::from_mode(0o755))?;
    Ok((directory, Tokens::new(Ok(t3))))
}

/// How many tokens the fake `t3` in `directory` has issued.
#[cfg(unix)]
pub(crate) fn issued(directory: &Path) -> usize {
    std::fs::read_to_string(directory.join("issued")).map_or(0, |runs| runs.lines().count())
}

#[cfg(unix)]
fn write_token(path: &Path, token: &str, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, token)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

/// The deck's request for a ticket, as `connect` makes it.
#[cfg(unix)]
fn ask(tokens: &mut Tokens, origin: &str, token_file: &Path) -> Result<String> {
    ticket(&agent(), origin, token_file, tokens)
}

#[cfg(unix)]
fn mode(path: &Path) -> Result<u32> {
    use std::os::unix::fs::PermissionsExt;
    Ok(std::fs::metadata(path)?.permissions().mode() & 0o777)
}

/// Reads one ticket request from `stream` and answers it with
/// `status(token)`: a ticket for 200, an empty reply otherwise. The bearer
/// token goes to `report` before the reply does, so a test holding its
/// ticket finds the token already recorded.
#[cfg(unix)]
pub(crate) fn answer_ticket(
    stream: &mut std::net::TcpStream,
    status: impl Fn(&str) -> u16,
    report: impl FnOnce(String),
) {
    let mut head = Vec::new();
    let mut byte = [0];
    while !head.ends_with(b"\r\n\r\n") && matches!(stream.read(&mut byte), Ok(1)) {
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head);
    let token = head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        .and_then(|(_, value)| value.trim().strip_prefix("Bearer "))
        .unwrap_or_default()
        .to_owned();
    let reply = match status(&token) {
        200 => {
            let body = r#"{"ticket":"ticket"}"#;
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        }
        status => {
            format!("HTTP/1.1 {status} Refused\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        }
    };
    report(token);
    #[expect(
        clippy::let_underscore_must_use,
        reason = "a client that hung up early fails its own assertions"
    )]
    let _ = stream.write_all(reply.as_bytes());
}

/// T3 Code's ticket endpoint on a loopback port, answering each request with
/// `status(token)`: a ticket for 200, an empty reply otherwise. Returns its
/// origin and the bearer tokens it was sent.
#[cfg(unix)]
fn ticket_server(status: fn(&str) -> u16) -> Result<(String, Arc<std::sync::Mutex<Vec<String>>>)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let origin = format!("http://{}", listener.local_addr()?);
    let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = Arc::clone(&sent);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            answer_ticket(&mut stream, status, |token| {
                log.lock().expect("ticket log").push(token);
            });
        }
    });
    Ok((origin, sent))
}

#[cfg(unix)]
#[test]
fn a_missing_token_is_issued_privately_and_used() -> Result<()> {
    let (directory, mut tokens) = token_scratch("missing")?;
    let token_file = directory.join("deck/token");
    let (origin, sent) = ticket_server(|token| if token == ISSUED { 200 } else { 401 })?;

    assert_eq!(ask(&mut tokens, &origin, &token_file)?, "ticket");
    assert_eq!(issued(&directory), 1);
    assert_eq!(*sent.lock().expect("ticket log"), [ISSUED]);
    assert_eq!(mode(&token_file)?, 0o600);
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_rejected_token_is_replaced_and_the_replacement_used() -> Result<()> {
    let (directory, mut tokens) = token_scratch("rejected")?;
    let token_file = directory.join("token");
    write_token(&token_file, "revoked-token", 0o600)?;
    let (origin, sent) = ticket_server(|token| if token == ISSUED { 200 } else { 401 })?;

    assert_eq!(ask(&mut tokens, &origin, &token_file)?, "ticket");
    assert_eq!(issued(&directory), 1);
    assert_eq!(*sent.lock().expect("ticket log"), ["revoked-token", ISSUED]);
    assert_eq!(read_token_file(&token_file)?, ISSUED);
    Ok(())
}

#[cfg(unix)]
#[test]
fn an_issued_token_that_is_rejected_too_is_not_replaced_until_the_file_changes() -> Result<()> {
    let (directory, mut tokens) = token_scratch("rejected-twice")?;
    let token_file = directory.join("token");
    let (origin, _) = ticket_server(|_| 403)?;
    let rejected = |result: Result<String>| {
        result.is_err_and(|error| error.downcast_ref::<token::Rejected>().is_some())
    };

    assert!(rejected(ask(&mut tokens, &origin, &token_file)));
    assert!(rejected(ask(&mut tokens, &origin, &token_file)));
    assert_eq!(issued(&directory), 1);

    // Another token in the file is a new one: it gets one replacement.
    write_token(&token_file, "another-token", 0o600)?;
    assert!(rejected(ask(&mut tokens, &origin, &token_file)));
    assert_eq!(issued(&directory), 2);
    Ok(())
}

#[cfg(unix)]
#[test]
fn other_token_failures_never_issue_or_touch_the_file() -> Result<()> {
    let (directory, mut tokens) = token_scratch("other-failures")?;
    let token_file = directory.join("token");
    let (refusing, _) = ticket_server(|_| 500)?;
    let (rejecting, _) = ticket_server(|_| 401)?;
    let closed = {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        format!("http://{}", listener.local_addr()?)
    };

    // A token file others can read is refused, even where T3 Code would
    // reject the token, and left as it is.
    write_token(&token_file, "shared-token", 0o644)?;
    assert!(ask(&mut tokens, &rejecting, &token_file).is_err());
    assert_eq!(std::fs::read_to_string(&token_file)?, "shared-token");
    assert_eq!(mode(&token_file)?, 0o644);

    // T3 Code not running, and any status but 401 and 403.
    write_token(&token_file, "good-token", 0o600)?;
    assert!(ask(&mut tokens, &closed, &token_file).is_err());
    assert!(ask(&mut tokens, &refusing, &token_file).is_err());
    assert_eq!(read_token_file(&token_file)?, "good-token");

    // A link to a token file that is not there stays a link.
    let linked = directory.join("linked-token");
    std::os::unix::fs::symlink(directory.join("absent"), &linked)?;
    assert!(ask(&mut tokens, &rejecting, &linked).is_err());
    assert!(std::fs::symlink_metadata(&linked)?.file_type().is_symlink());

    // A link to a token T3 Code rejects belongs to what manages it: it stays
    // a link to the same file.
    let managed = directory.join("managed");
    write_token(&managed, "managed-token", 0o600)?;
    std::fs::remove_file(&linked)?;
    std::os::unix::fs::symlink(&managed, &linked)?;
    assert!(ask(&mut tokens, &rejecting, &linked).is_err());
    assert!(std::fs::symlink_metadata(&linked)?.file_type().is_symlink());
    assert_eq!(read_token_file(&managed)?, "managed-token");

    assert_eq!(issued(&directory), 0);
    Ok(())
}

/// A scratch directory for one runtime-file test.
fn runtime_scratch(name: &str) -> Result<std::path::PathBuf> {
    let directory =
        std::env::temp_dir().join(format!("baredeck-runtime-{name}-{}", std::process::id()));
    if directory.exists() {
        std::fs::remove_dir_all(&directory)?;
    }
    std::fs::create_dir_all(&directory)?;
    Ok(directory)
}

#[test]
fn the_address_is_found_in_t3_codes_runtime_file_and_only_a_loopback_one() -> Result<()> {
    let directory = runtime_scratch("discover")?;
    let path = directory.join("server-runtime.json");

    // As T3 Code 0.1.13 writes it.
    let written = r#"{"version":1,"pid":5503,"host":"127.0.0.1","port":3773,"origin":"http://127.0.0.1:3773","startedAt":"2026-12-05T10:00:00.000Z","serverVersion":"0.1.13"}"#;
    std::fs::write(&path, written)?;
    assert_eq!(
        discover(&path)?,
        Address {
            origin: "http://127.0.0.1:3773".into(),
            automatic: true,
            version: Some("0.1.13".into()),
        }
    );
    assert_eq!(std::fs::read_to_string(&path)?, written);

    // No file: T3 Code has not started.
    let missing = discover(&directory.join("absent.json")).unwrap_err();
    assert_eq!(missing.to_string(), NOT_RUNNING);

    // A file that isn't what T3 Code writes says so, and isn't "not running".
    for malformed in ["", "{", r#"{"port":3773}"#, r#"{"origin":3773}"#] {
        std::fs::write(&path, malformed)?;
        let error = format!("{:#}", discover(&path).unwrap_err());
        assert!(error.contains("server-runtime.json"), "{error}");
        assert_ne!(error, NOT_RUNNING);
    }

    // An address off this computer is never used.
    for origin in [
        "http://192.168.1.20:3773",
        "https://127.0.0.1:3773",
        "http://example.com:3773",
    ] {
        std::fs::write(&path, format!(r#"{{"origin":"{origin}"}}"#))?;
        let error = format!("{:#}", discover(&path).unwrap_err());
        assert!(error.contains("won't use"), "{origin}: {error}");
    }
    Ok(())
}

#[test]
fn a_custom_address_takes_the_version_only_from_a_runtime_file_that_matches() -> Result<()> {
    let directory = runtime_scratch("custom-version")?;
    let runtime = directory.join("server-runtime.json");
    std::fs::write(
        &runtime,
        r#"{"origin":"http://127.0.0.1:3773","serverVersion":"0.1.13"}"#,
    )?;
    let keys = "{ type = \"empty\" },".repeat(crate::config::KEYS);
    let custom = |origin: &str| {
        Config::parse(
            Path::new("/decks/deck.toml"),
            format!(
                "origin = \"{origin}\"\ntoken_file = \"token\"\nbrightness = 60\nkeys = [{keys}]\n"
            )
            .as_bytes(),
        )
    };

    let same = address(&custom("http://localhost:3773")?, &Ok(runtime.clone()))?;
    assert_eq!(same.version.as_deref(), Some("0.1.13"));
    assert!(!same.automatic);

    let other = address(&custom("http://127.0.0.1:4000")?, &Ok(runtime.clone()))?;
    assert_eq!(other.version, None);
    assert_eq!(other.origin, "http://127.0.0.1:4000");

    // No runtime file: the custom address is still used, version unknown.
    let missing = address(
        &custom("http://127.0.0.1:3773")?,
        &Ok(directory.join("absent.json")),
    )?;
    assert_eq!(missing.origin, "http://127.0.0.1:3773");
    assert_eq!(missing.version, None);
    Ok(())
}

/// A connection the deck dropped stops waiting to retry at once, so its
/// thread ends now; one still wanted waits out its delay.
#[test]
fn the_retry_wait_ends_when_the_deck_drops_the_connection() -> Result<()> {
    let (commands, queue) = command_channel()?;
    assert!(back_off(&queue, Duration::from_millis(50)));

    drop(commands);
    let started = Instant::now();
    assert!(!back_off(&queue, MAX_RECONNECT_DELAY));
    assert!(started.elapsed() < TIMEOUT);
    Ok(())
}

/// Every key kind that shows or acts on T3 Code wants the connection, alone
/// among empty keys; empty and plugin keys never do.
#[test]
fn only_a_deck_with_a_t3_code_key_wants_t3_code() {
    use crate::config::{Count, Provider};
    let deck = |keys: [Key; KEYS]| Config {
        origin: None,
        token_file: "token".into(),
        brightness: 60,
        start_at_login: false,
        show_menu_bar_icon: true,
        keys,
        plugins: Default::default(),
        file: Default::default(),
    };
    let with = |key: Key| {
        let mut keys: [Key; KEYS] = std::array::from_fn(|_| Key::Empty);
        keys[7] = key;
        deck(keys)
    };
    let plugin = || Key::Plugin {
        action: "com.example.net.clients".to_owned(),
        settings: Default::default(),
    };

    assert!(!wanted(&with(Key::Empty)));
    assert!(!wanted(&with(plugin())));
    assert!(!wanted(&deck(std::array::from_fn(|_| plugin()))));
    for key in [
        Key::Count {
            state: Count::Working,
        },
        Key::Count {
            state: Count::Needs,
        },
        Key::Count { state: Count::Plan },
        Key::Count {
            state: Count::Failed,
        },
        Key::Unseen,
        Key::MostUrgent,
        Key::Overview,
        Key::WeeklyLimit {
            provider: Provider::Codex,
        },
        Key::WeeklyLimit {
            provider: Provider::ClaudeAgent,
        },
        Key::New,
        Key::Model,
        Key::Effort,
        Key::Send {
            template: SendTemplate::Continue,
        },
        Key::Plan,
    ] {
        assert!(wanted(&with(key.clone())), "{key:?}");
    }
    // One T3 Code key among plugin keys is enough.
    let mut mixed: [Key; KEYS] = std::array::from_fn(|_| plugin());
    mixed[0] = Key::Overview;
    assert!(wanted(&deck(mixed)));
}
