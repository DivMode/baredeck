use std::net::{Ipv4Addr, TcpListener};

use super::*;
use crate::{
    config::{KEYS, SendTemplate},
    device::{ButtonEvent, ButtonState, ButtonTarget, ButtonTargets},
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

fn connect(show_limits: bool, with_controls: bool) -> Result<Harness> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let address = listener.local_addr()?;
    let stream = TcpStream::connect(address)?;
    let (commands, queue) = command_channel()?;
    let (views, updates) = watch::channel(None);
    let (opens, opened) = async_mpsc::unbounded_channel();
    let client = thread::spawn(move || -> Result<()> {
        let stream = DeadlineStream {
            stream,
            read_deadline: Instant::now() + TIMEOUT,
            wake: Some(queue.wake.try_clone()?),
        };
        let (mut socket, _) = ws::client::client(format!("ws://{address}/"), stream)
            .map_err(|_| anyhow!("upgrade fixture socket"))?;
        let mut board = Board::default();
        let controls = with_controls.then(|| ControlSession::new(&mut board, &opens));
        subscribe(
            &mut socket,
            &views,
            show_limits,
            Role::Deck,
            &queue,
            controls,
        )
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
    } = connect(false, true)?;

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
    peer.get_mut().write_all(&[remainder.len() as u8])?;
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
        assert!(buttons.transition(10, true, down_at, &targets).is_none());
        let up_at = down_at + Duration::from_millis(held_ms);
        let ButtonEvent::Control {
            index,
            control,
            thread,
            held,
        } = buttons
            .transition(10, false, up_at, &targets)
            .context("send on key up")?
        else {
            panic!("send key should produce a control press");
        };
        assert!(buttons.transition(10, false, up_at, &targets).is_none());
        press(index, control, thread.as_deref(), held)?;
        let view = current_view(&mut updates, |view| {
            view.controls
                .as_ref()
                .is_some_and(|controls| controls.review.is_some())
        })
        .await?;
        let Face::ControlReview(card) = Face::for_key(
            10,
            Key::Send {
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
        Face::for_key(11, Key::Plan, Some(&view)),
        Face::ControlResult("Read-only")
    );
    assert!(matches!(
        Face::for_key(8, Key::Model, Some(&view)),
        Face::Control(_)
    ));
    let preview = crate::render::Renderer::new()?;
    assert_ne!(
        preview.jpeg(&Face::for_key(11, Key::Plan, Some(&view)), false)?,
        preview.jpeg(&Face::for_key(8, Key::Model, Some(&view)), false)?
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
    } = connect(true, false)?;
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
