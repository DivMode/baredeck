use std::{cell::RefCell, os::unix::fs::PermissionsExt, rc::Rc, time::Duration};

use image::GenericImageView;

use super::*;
use crate::{
    config::{KEYS, Key},
    device::{ButtonTargets, Deck},
    state::Attention,
    t3::protocol::{ConfigItem, ShellItem},
};

const SNAPSHOT: &[u8] = include_bytes!("../tests/fixtures/snapshot.json");

#[test]
fn recorded_snapshot_and_shell_updates_match_status_and_activity() -> Result<()> {
    let (mut shell, mut server) = read_recording(SNAPSHOT)?;
    let now = Stamp::from_iso("2026-12-03T13:10:00.000Z").unwrap();
    let (view, wake) = View::derive(&shell.threads, server.as_ref(), now);
    assert!(wake == Stamp::from_iso("2026-12-03T13:15:00.000Z"));
    assert_eq!(
        (
            view.working,
            view.needs,
            view.plan,
            view.failed,
            view.done_unseen
        ),
        (1, 3, 1, 1, 2)
    );
    assert_eq!(view.unread, 2);
    assert_eq!(view.newest_unread.unwrap().id, "unseen");
    assert_eq!(view.most_urgent.unwrap().id, "parent");
    for (reading, expected) in [(view.codex_weekly, 63), (view.claude_weekly, 22)] {
        let reading = reading.unwrap();
        assert_eq!(reading.left, expected);
        assert!(reading.reset_date.is_some());
        assert!(!reading.stale);
    }

    let apply =
        |shell: &mut Shell, item: &str| shell.apply(serde_json::from_str::<ShellItem>(item)?);
    assert!(apply(
        &mut shell,
        r#"{"kind":"thread.removed","location":"active","sequence":83,"threadId":"child"}"#
    )?);
    let (view, _) = View::derive(&shell.threads, server.as_ref(), now);
    let urgent = view.most_urgent.unwrap();
    assert_eq!(urgent.id, "approval");
    assert_eq!(urgent.state, Attention::Approval);
    assert_eq!(view.needs, 2);
    assert!(!apply(
        &mut shell,
        r#"{"kind":"thread.removed","location":"active","sequence":82,"threadId":"approval"}"#
    )?);
    assert!(!apply(
        &mut shell,
        r#"{"kind":"snapshot","snapshot":{"snapshotSequence":90,"threads":[]},"resolvedRepositoryIdentityRoots":[]}"#
    )?);
    assert!(shell.threads.contains_key("approval"));

    let raw: serde_json::Value = serde_json::from_slice(SNAPSHOT)?;
    let mut late = raw["serverConfig"].clone();
    late.as_object_mut().unwrap().remove("usageLimitSources");
    let update = serde_json::json!({"type":"snapshot","config":late});
    assert!(serde_json::from_value::<ConfigItem>(update)?.apply(&mut server)?);
    let expiry = Stamp::from_iso("2026-12-03T13:15:00.000Z").unwrap();
    let (view, _) = View::derive(&shell.threads, server.as_ref(), expiry);
    let weekly = view.codex_weekly.unwrap();
    assert_eq!(weekly.left, 63);
    assert!(weekly.stale);
    assert!(!view.claude_weekly.unwrap().stale);

    let mut updated = raw["snapshot"]["threads"][6].clone();
    updated["lastVisitedAt"] = serde_json::Value::Null;
    let changed = serde_json::json!({"kind":"thread.updated","location":"active","sequence":84,"thread":updated});
    assert!(apply(&mut shell, &changed.to_string())?);
    assert!(apply(
        &mut shell,
        r#"{"kind":"thread.removed","location":"active","sequence":85,"threadId":"approval"}"#
    )?);
    assert!(apply(
        &mut shell,
        r#"{"kind":"thread.removed","location":"active","sequence":86,"threadId":"answer"}"#
    )?);
    let (view, _) = View::derive(&shell.threads, server.as_ref(), now);
    assert_eq!(view.most_urgent.unwrap().id, "failed");
    assert_eq!(view.newest_unread.unwrap().id, "failed");
    assert_eq!(view.done_unseen, 2);

    let mut child = raw["snapshot"]["threads"][9].clone();
    child["pendingRuntimeRequest"]["kind"] = "user_input".into();
    let changed = serde_json::json!({"kind":"thread.updated","location":"active","sequence":87,"thread":child});
    assert!(apply(&mut shell, &changed.to_string())?);
    let (view, _) = View::derive(&shell.threads, server.as_ref(), now);
    let urgent = view.most_urgent.as_ref().unwrap();
    assert_eq!(urgent.id, "failed");
    assert_eq!(urgent.state, Attention::Failed);
    assert!(!Face::for_key(Key::MostUrgent, Some(&view)).blinks());
    assert_eq!(view.needs, 0);

    let mut card = raw["snapshot"]["threads"][9].clone();
    card["pendingRuntimeRequest"]["kind"] = "user_input".into();
    card["pendingRuntimeRequest"]["userOnly"] = true.into();
    let changed = serde_json::json!({"kind":"thread.updated","location":"active","sequence":88,"thread":card});
    assert!(apply(&mut shell, &changed.to_string())?);
    let (view, _) = View::derive(&shell.threads, server.as_ref(), now);
    assert_eq!(view.needs, 1);
    assert_eq!(view.most_urgent.as_ref().unwrap().id, "parent");
    assert!(Face::for_key(Key::MostUrgent, Some(&view)).blinks());

    // A fork owns its delegated question. Give its source a newer update
    // so the source would win if both inherited the same urgency.
    let mut source = raw["snapshot"]["threads"][5].clone();
    source["updatedAt"] = "2026-11-23T19:00:00.000Z".into();
    let mut fork = raw["snapshot"]["threads"][10].clone();
    fork["lineage"]["parentThreadId"] = source["id"].clone();
    fork["lineage"]["relationshipToParent"] = "fork".into();
    for (sequence, thread) in [(89, source), (90, fork.clone())] {
        let changed = serde_json::json!({
            "kind": "thread.updated", "location": "active", "sequence": sequence, "thread": thread
        });
        assert!(apply(&mut shell, &changed.to_string())?);
    }
    let (view, _) = View::derive(&shell.threads, server.as_ref(), now);
    assert_eq!(view.needs, 1);
    assert_eq!(view.most_urgent.as_ref().unwrap().id, "parent");
    assert!(Face::for_key(Key::MostUrgent, Some(&view)).blinks());

    fork["settledOverride"] = "settled".into();
    let changed = serde_json::json!({
        "kind": "thread.updated", "location": "active", "sequence": 91, "thread": fork
    });
    assert!(apply(&mut shell, &changed.to_string())?);
    let (view, _) = View::derive(&shell.threads, server.as_ref(), now);
    assert_eq!(view.needs, 1);
    assert_eq!(view.most_urgent.as_ref().unwrap().id, "parent");
    assert!(Face::for_key(Key::MostUrgent, Some(&view)).blinks());
    Ok(())
}

#[test]
fn only_a_new_question_wakes_a_snoozed_thread_early() -> Result<()> {
    let recorded: serde_json::Value = serde_json::from_slice(SNAPSHOT)?;
    let mut thread = recorded["snapshot"]["threads"][1].clone();
    thread["snoozedAt"] = "2026-11-23T08:45:00.000Z".into();
    thread["snoozedUntil"] = "2026-11-23T12:00:00.000Z".into();
    let recording = serde_json::json!({"snapshotSequence": 82, "threads": [thread]});
    let (mut shell, _) = read_recording(recording.to_string().as_bytes())?;
    let now = Stamp::from_iso("2026-11-23T10:00:00.000Z").unwrap();
    let deadline = Stamp::from_iso("2026-11-23T12:00:00.000Z").unwrap();

    let (view, wake) = View::derive(&shell.threads, None, now);
    assert_eq!(view.needs, 0);
    assert!(view.most_urgent.is_none());
    assert!(!Face::for_key(Key::Overview, Some(&view)).blinks());
    assert!(wake == Some(deadline));
    assert_eq!(View::derive(&shell.threads, None, deadline).0.needs, 1);

    thread["pendingRuntimeRequest"]["createdAt"] = "2026-11-23T09:00:00.000Z".into();
    let update = serde_json::json!({
        "kind": "thread.updated", "sequence": 83, "location": "active", "thread": thread
    });
    assert!(shell.apply(serde_json::from_value::<ShellItem>(update)?)?);
    let (view, wake) = View::derive(&shell.threads, None, now);
    assert_eq!(view.needs, 1);
    assert_eq!(view.most_urgent.as_ref().unwrap().id, "answer");
    assert!(Face::for_key(Key::MostUrgent, Some(&view)).blinks());
    assert!(wake.is_none());
    Ok(())
}

#[test]
fn a_subagent_approval_stays_on_its_owner_even_when_settled() -> Result<()> {
    let recorded: serde_json::Value = serde_json::from_slice(SNAPSHOT)?;
    let threads = &recorded["snapshot"]["threads"];
    // `parent` owns a subagent asking for approval, and is itself a fork of a
    // newer thread. The fork's source cannot answer the approval.
    let mut source = threads[5].clone();
    source["updatedAt"] = "2026-12-03T13:00:00.000Z".into();
    let mut owner = threads[10].clone();
    owner["lineage"]["parentThreadId"] = source["id"].clone();
    owner["lineage"]["relationshipToParent"] = "fork".into();
    let child = threads[9].clone();
    let recording = serde_json::json!({
        "snapshotSequence": 82, "threads": [source, owner.clone(), child]
    });
    let (mut shell, _) = read_recording(recording.to_string().as_bytes())?;
    let now = Stamp::from_iso("2026-12-03T13:10:00.000Z").unwrap();

    let (view, _) = View::derive(&shell.threads, None, now);
    assert_eq!(view.needs, 1);
    let urgent = view.most_urgent.as_ref().unwrap();
    assert_eq!(
        (urgent.id.as_str(), urgent.state),
        ("parent", Attention::Approval)
    );
    assert!(Face::for_key(Key::MostUrgent, Some(&view)).blinks());

    // Settling the owner does not stop its subagent, so the approval stays
    // actionable there.
    owner["settledOverride"] = "settled".into();
    let update = serde_json::json!({
        "kind": "thread.updated", "sequence": 83, "location": "active", "thread": owner
    });
    assert!(shell.apply(serde_json::from_value::<ShellItem>(update)?)?);
    let (view, _) = View::derive(&shell.threads, None, now);
    assert_eq!(view.needs, 1);
    let urgent = view.most_urgent.as_ref().unwrap();
    assert_eq!(
        (urgent.id.as_str(), urgent.state),
        ("parent", Attention::Approval)
    );
    assert!(Face::for_key(Key::MostUrgent, Some(&view)).blinks());
    Ok(())
}

#[test]
fn a_subagent_approval_reaches_the_owner_through_a_side_chat() -> Result<()> {
    let recorded: serde_json::Value = serde_json::from_slice(SNAPSHOT)?;
    let threads = &recorded["snapshot"]["threads"];
    let owner = threads[10].clone();
    let mut side_chat = threads[5].clone();
    side_chat["lineage"]["parentThreadId"] = owner["id"].clone();
    side_chat["lineage"]["sideChat"] = true.into();
    let mut child = threads[9].clone();
    child["lineage"]["parentThreadId"] = side_chat["id"].clone();
    let recording = serde_json::json!({
        "snapshotSequence": 82, "threads": [owner, side_chat, child]
    });
    let (shell, _) = read_recording(recording.to_string().as_bytes())?;
    let now = Stamp::from_iso("2026-12-03T13:10:00.000Z").unwrap();

    // T3 Code flags both the side chat and the thread that owns it.
    let (view, _) = View::derive(&shell.threads, None, now);
    assert_eq!(view.needs, 2);
    assert_eq!(
        view.most_urgent.as_ref().unwrap().state,
        Attention::Approval
    );
    Ok(())
}

#[test]
fn a_side_chats_own_approval_marks_its_parent() -> Result<()> {
    let recorded: serde_json::Value = serde_json::from_slice(SNAPSHOT)?;
    let threads = &recorded["snapshot"]["threads"];
    let owner = threads[10].clone();
    let mut side_chat = threads[0].clone();
    side_chat["lineage"]["parentThreadId"] = owner["id"].clone();
    side_chat["lineage"]["sideChat"] = true.into();
    let recording = serde_json::json!({"snapshotSequence": 82, "threads": [owner, side_chat]});
    let (shell, _) = read_recording(recording.to_string().as_bytes())?;
    let now = Stamp::from_iso("2026-12-03T13:10:00.000Z").unwrap();
    assert_eq!(View::derive(&shell.threads, None, now).0.needs, 2);
    Ok(())
}

#[test]
fn pooled_codex_weekly_weighs_plans_and_ignores_accounts_without_a_weekly_window() -> Result<()> {
    let mut recorded: serde_json::Value = serde_json::from_slice(SNAPSHOT)?;
    let config = &mut recorded["serverConfig"];
    // Native login (Pro 200, its hub duplicate reports 49% used) and a Plus
    // account at 25%: T3 Code weighs them 20:1.
    config["providers"][0]["auth"]["label"] = "ChatGPT Pro 200 Subscription".into();
    let accounts = config["usageLimitSources"][0]["accounts"]
        .as_array_mut()
        .unwrap();
    accounts[1]["plan"] = "ChatGPT Plus Subscription".into();
    // A Free account reports a monthly window only, from long ago. It
    // contributes nothing weekly, so it cannot make the weekly tile stale.
    accounts.push(serde_json::json!({
        "id": "codex-hub-free", "driver": "codex", "email": "free@example.invalid",
        "plan": "ChatGPT Free",
        "usageLimits": {"checkedAt": "2026-12-03T10:00:00.000Z", "windows": [
            {"id": "monthly", "kind": "monthly", "label": "Monthly", "usedPercent": 90,
             "resetsAt": "2026-12-20T12:00:00.000Z"}
        ]}
    }));
    let (shell, server) = read_recording(recorded.to_string().as_bytes())?;
    let now = Stamp::from_iso("2026-12-03T13:10:00.000Z").unwrap();
    let weekly = View::derive(&shell.threads, server.as_ref(), now)
        .0
        .codex_weekly
        .unwrap();
    // (49 × 20 + 25 × 1) / 21 = 47.9% used.
    assert_eq!(weekly.left, 52);
    assert!(!weekly.stale);
    Ok(())
}

fn scratch_file(name: &str) -> Result<PathBuf> {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
    fs::create_dir_all(&directory)?;
    Ok(directory.join(format!("test-{}-{name}", std::process::id())))
}

#[test]
fn config_load_rejects_a_malformed_explicit_port() -> Result<()> {
    let path = scratch_file("origin.toml")?;
    let example = include_str!("../examples/t3-deck.toml");
    fs::write(&path, example.replace(":3773", ":37730x"))?;
    let result = Config::load(&path);
    fs::remove_file(&path)?;
    assert!(result.is_err(), "invalid port was silently accepted");
    Ok(())
}

#[test]
fn token_reader_rejects_a_publicly_readable_file() -> Result<()> {
    let path = scratch_file("bearer")?;
    fs::write(&path, "synthetic-token\n")?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
    let public = t3::read_token_file(&path);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    let private = t3::read_token_file(&path);
    fs::remove_file(&path)?;
    let error = public.expect_err("publicly readable token file was accepted");
    assert!(error.to_string().contains("0600"));
    assert_eq!(private?, "synthetic-token");
    Ok(())
}

type Write = (u8, Vec<u8>);

#[derive(Clone, Default)]
struct RecordingDeck {
    writes: Rc<RefCell<Vec<Write>>>,
}

impl RecordingDeck {
    fn take(&self) -> Vec<Write> {
        self.writes.take()
    }
}

impl Deck for RecordingDeck {
    fn set_key_image(&mut self, index: u8, jpeg: &[u8]) -> Result<()> {
        self.writes.borrow_mut().push((index, jpeg.to_vec()));
        Ok(())
    }
}

#[test]
fn only_changed_keys_write_to_the_device() -> Result<()> {
    let keys = Config::load(Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/examples/t3-deck.toml"
    )))?
    .keys;
    let (shell, server) = read_recording(SNAPSHOT)?;
    let (mut view, _) = View::derive(&shell.threads, server.as_ref(), Stamp::now());
    let deck = RecordingDeck::default();
    let targets = ButtonTargets::default();
    let mut controller = Controller::new(deck.clone(), keys, targets.clone())?;
    let now = Instant::now();

    controller.update(Some(&view), now)?;
    let first = deck.take();
    assert_eq!(first.len(), KEYS);
    for (key, jpeg) in &first {
        let image = image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg)?;
        assert_eq!(image.dimensions(), (72, 72), "key {key}");
    }
    controller.update(Some(&view), now)?;
    assert!(deck.take().is_empty());

    // Changing the target ID with an identical title/state changes the button
    // target without changing any pixels.
    let before = targets.capture(6).unwrap();
    view.most_urgent.as_mut().unwrap().id = "another-target".into();
    controller.update(Some(&view), now)?;
    assert!(deck.take().is_empty());
    assert_eq!(before.thread_id, "parent");
    assert_eq!(targets.capture(6).unwrap().thread_id, "another-target");

    view.working += 1;
    controller.update(Some(&view), now)?;
    let updated = deck.take();
    let indices = |writes: &[Write]| writes.iter().map(|(key, _)| *key).collect::<Vec<_>>();
    assert_eq!(indices(&updated), [0, 5]);

    controller.tick(now + Duration::from_millis(500))?;
    let alternate = deck.take();
    assert_eq!(indices(&alternate), [1, 5, 6]);
    assert_ne!(alternate[0].1, first[1].1);
    assert_ne!(alternate[1].1, updated[1].1);
    assert_ne!(alternate[2].1, first[6].1);

    controller.tick(now + Duration::from_secs(1))?;
    assert_eq!(
        deck.take(),
        vec![first[1].clone(), updated[1].clone(), first[6].clone()]
    );

    let title = &mut view.newest_unread.as_mut().unwrap().title;
    *title = "Two lines of text use up the visible space and this is the original ending".into();
    controller.update(Some(&view), now + Duration::from_secs(1))?;
    assert_eq!(indices(&deck.take()), [3]);
    view.newest_unread
        .as_mut()
        .unwrap()
        .title
        .push_str(" edited beyond the ellipsis");
    controller.update(Some(&view), now + Duration::from_secs(1))?;
    assert!(deck.take().is_empty());
    Ok(())
}

#[test]
fn waiting_arms_the_blink_and_clearing_waiting_disarms_it() -> Result<()> {
    let mut keys = [Key::Empty; KEYS];
    keys[0] = Key::Count {
        state: config::Count::Needs,
    };
    keys[1] = Key::Count {
        state: config::Count::Plan,
    };
    let deck = RecordingDeck::default();
    let mut controller = Controller::new(deck.clone(), keys, ButtonTargets::default())?;
    let now = Instant::now();
    let mut view = View {
        plan: 1,
        ..View::default()
    };
    controller.update(Some(&view), now)?;
    deck.take();
    assert_eq!(controller.blink_deadline(), None);

    view.needs = 1;
    controller.update(Some(&view), now)?;
    deck.take();
    let first_tick = now + Duration::from_millis(500);
    assert_eq!(controller.blink_deadline(), Some(first_tick));
    controller.tick(first_tick - Duration::from_millis(1))?;
    assert!(deck.take().is_empty());
    controller.tick(first_tick)?;
    assert_eq!(deck.take()[0].0, 0);

    view.needs = 0;
    controller.update(Some(&view), first_tick)?;
    deck.take();
    assert_eq!(controller.blink_deadline(), None);
    controller.tick(first_tick + Duration::from_secs(1))?;
    assert!(deck.take().is_empty());

    view.needs = 1;
    controller.update(Some(&view), first_tick)?;
    assert!(controller.blink_deadline().is_some());
    controller.update(None, first_tick)?;
    assert_eq!(controller.blink_deadline(), None);
    Ok(())
}

#[test]
fn service_agent_keeps_paths_with_xml_characters_intact() -> Result<()> {
    let program = Path::new("/Users/a&b/bin/baredeck");
    let config = Path::new("/Users/a&b/decks/<main>.toml");
    let log = Path::new("/Users/a&b/Library/Logs/baredeck.log");
    let path = scratch_file("agent.plist")?;
    fs::write(&path, service::agent_plist(program, config, log))?;
    // macOS's own parser is the contract launchd reads the file with.
    let output = Command::new("/usr/bin/plutil")
        .args(["-convert", "json", "-o", "-"])
        .arg(&path)
        .output()?;
    fs::remove_file(&path)?;
    assert!(output.status.success(), "plutil rejected the agent plist");
    let agent: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(agent["Label"], service::LABEL);
    assert_eq!(
        agent["ProgramArguments"],
        serde_json::json!([
            "/Users/a&b/bin/baredeck",
            "run",
            "--config",
            "/Users/a&b/decks/<main>.toml"
        ])
    );
    assert_eq!(
        agent["StandardErrorPath"],
        "/Users/a&b/Library/Logs/baredeck.log"
    );
    assert_eq!(agent["KeepAlive"], true);
    Ok(())
}
